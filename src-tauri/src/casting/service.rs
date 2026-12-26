use super::{CastAdapterSession, CastLoadError, CastLoadGuard, CastMediaDescriptor, CastProtocolAdapter, CastProtocolCommand, CastReceiverStatus};
use super::state::{ActiveCastSession, CastingState};
use futures_util::future::join_all;
use soia_protocol::{CastDeviceDto, CastErrorCodeDto, CastErrorDto, CastPhaseDto, CastSnapshotDto};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};

#[derive(Default)]
struct ReceiverOperations {
    control_revision: u64,
    next_status_poll: u64,
    latest_status_poll: u64,
}

#[must_use]
pub(crate) struct PendingCastRequest<'a>(&'a AtomicUsize);

impl Drop for PendingCastRequest<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

enum SessionCleanup {
    Disconnect,
    RollbackLoad,
}

/// Protocol-neutral Core owner for receiver discovery and one active cast session. Every async
/// completion is checked against the Core session ID so a previous device cannot overwrite a
/// newer selection.
pub(crate) struct CastingService {
    local_receiver: Option<crate::cast_receiver::Receiver>,
    adapters: Vec<Arc<dyn CastProtocolAdapter>>,
    state: Mutex<CastingState>,
    snapshot_sender: watch::Sender<CastSnapshotDto>,
    discovery: AsyncMutex<()>,
    receiver_operations: AsyncMutex<ReceiverOperations>,
    playback_control_revision: AtomicU64,
    pending_playback_controls: AtomicUsize,
    pending_disconnects: AtomicUsize,
    disconnect_request_revision: watch::Sender<u64>,
}

impl CastingService {
    pub(crate) fn new(adapters: Vec<Arc<dyn CastProtocolAdapter>>) -> Self {
        let (snapshot_sender, _) = watch::channel(CastSnapshotDto::default());
        Self {
            local_receiver: None,
            adapters,
            state: Mutex::new(CastingState::default()),
            snapshot_sender,
            discovery: AsyncMutex::new(()),
            receiver_operations: AsyncMutex::new(ReceiverOperations::default()),
            playback_control_revision: AtomicU64::new(0),
            pending_playback_controls: AtomicUsize::new(0),
            pending_disconnects: AtomicUsize::new(0),
            disconnect_request_revision: watch::channel(0).0,
        }
    }

    pub(crate) fn with_local_receiver(mut self, receiver: crate::cast_receiver::Receiver) -> Self {
        self.local_receiver = Some(receiver);
        self
    }

    pub(crate) fn current_snapshot(&self) -> CastSnapshotDto {
        self.snapshot_sender.borrow().clone()
    }

    pub(crate) fn current_snapshot_with_position(&self) -> (CastSnapshotDto, Option<f64>) {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.snapshot(), state.active.as_ref().and_then(|active| active.progress.position))
    }

    pub(crate) fn current_receiver_sample(&self) -> (CastSnapshotDto, Option<CastReceiverStatus>) {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.snapshot(), state.active.as_ref().map(|active| active.status.clone()))
    }

    // An explicit pause survives polls, volume changes and seeking while paused.
    // Only this LOAD's duration can corroborate a missing receiver duration.
    pub(crate) fn remux_autoplay_duration(&self, session_id: &str) -> Option<f64> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let active = state.active.as_ref()?;
        if active.session_id != session_id || active.pause_requested {
            return None;
        }
        active.source_duration.filter(|duration| duration.is_finite() && *duration > 0.0)
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<CastSnapshotDto> {
        self.snapshot_sender.subscribe()
    }

    pub(crate) fn devices(&self) -> Vec<CastDeviceDto> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .devices
            .clone()
    }

    /// Revoke the active LAN media lease synchronously during application shutdown. The adapter
    /// transport is closed separately on a best-effort async path, but no receiver can continue
    /// fetching media from this process once this method returns.
    pub(crate) fn revoke_active_media_lease(&self) {
        let session_id = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .as_ref()
            .map(|active| active.session_id.clone());
        if let Some(session_id) = session_id {
            crate::media_gateway::revoke_cast_media_session(&session_id);
        }
    }

    pub(crate) fn active_media_ended_naturally(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .as_ref()
            .is_some_and(|active| {
                active.session_id == session_id && active.status.ended_naturally
            })
    }

    pub(crate) fn playback_control_revision(&self, session_id: &str) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.active.as_ref()?.session_id == session_id)
            .then(|| self.playback_control_revision.load(Ordering::Acquire))
    }

    /// Registers a validated playback control before it waits for command admission.
    pub(crate) fn begin_playback_control_request(&self, session_id: &str) -> Option<PendingCastRequest<'_>> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let active = state.active.as_ref()?;
        if active.session_id != session_id || active.adapter_session.is_none() {
            return None;
        }
        self.pending_playback_controls.fetch_add(1, Ordering::AcqRel);
        self.playback_control_revision.fetch_add(1, Ordering::AcqRel);
        Some(PendingCastRequest(&self.pending_playback_controls))
    }

    pub(crate) fn playback_control_pending(&self) -> bool {
        self.pending_playback_controls.load(Ordering::Acquire) != 0
    }

    /// Holds the disconnect intent while the caller waits for playback admission and cleanup.
    pub(crate) fn begin_disconnect_request(&self) -> PendingCastRequest<'_> {
        self.pending_disconnects.fetch_add(1, Ordering::AcqRel);
        self.disconnect_request_revision.send_modify(|revision| *revision = revision.wrapping_add(1));
        self.playback_control_revision.fetch_add(1, Ordering::AcqRel);
        PendingCastRequest(&self.pending_disconnects)
    }

    pub(crate) fn disconnect_pending(&self) -> bool {
        self.pending_disconnects.load(Ordering::Acquire) != 0
    }

    pub(crate) fn disconnect_request_revision(&self) -> Option<u64> {
        let revision = *self.disconnect_request_revision.borrow();
        (!self.disconnect_pending()).then_some(revision)
    }

    pub(crate) async fn disconnected_since(&self, revision: u64) {
        let mut changes = self.disconnect_request_revision.subscribe();
        let _ = changes.wait_for(|current| *current != revision).await;
    }

    #[cfg(test)]
    pub(crate) async fn discover(&self) -> Result<Vec<CastDeviceDto>, CastErrorDto> {
        self.discover_devices(false).await
    }

    pub(crate) async fn discover_devices(&self, background: bool) -> Result<Vec<CastDeviceDto>, CastErrorDto> {
        // Keep the adapters' discovery caches and the device list in the same
        // scan order. Receiver controls remain independent of discovery I/O.
        let requested_revision = self.current_snapshot().revision;
        let _scan = self.discovery.lock().await;
        self.publish_discovery(|state| {
            // Opening the menu refreshes devices, but does not acknowledge a session error.
            let preserve_error = background && state.last_error.as_ref()
                .is_some_and(|error| error.code != CastErrorCodeDto::DiscoveryFailed);
            if state.active.is_some() || state.revision != requested_revision || preserve_error {
                return false;
            }
            state.phase = CastPhaseDto::Discovering;
            state.last_error = None;
            true
        });

        let results = join_all(self.adapters.iter().map(|adapter| adapter.discover())).await;
        let mut devices = Vec::new();
        let mut first_error = None;
        for result in results {
            match result {
                Ok(mut found) => devices.append(&mut found),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(receiver) = &self.local_receiver {
            devices.retain(|device| device.protocol != soia_protocol::CastProtocolDto::Dlna || !receiver.is_self(&device.id));
        }
        devices.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.id.cmp(&right.id))
        });
        devices.dedup_by(|left, right| left.protocol == right.protocol && left.id == right.id);
        let result = devices.clone();
        let mut scan_error = None;
        self.publish_discovery(|state| {
            state.devices = devices;
            // Only finish a discovery phase we still own. A command may have
            // failed and released the session while the scan was in flight.
            if state.phase != CastPhaseDto::Discovering {
                return false;
            }
            state.phase = first_error
                .as_ref()
                .map(|_| CastPhaseDto::Error)
                .unwrap_or(CastPhaseDto::Idle);
            state.last_error = first_error;
            // The client displays a rejected scan ahead of snapshot errors.
            // Only surface the failure if this scan still owns the phase.
            scan_error = state.last_error.clone();
            true
        });
        if result.is_empty() {
            if let Some(error) = scan_error {
                return Err(error);
            }
        }
        Ok(result)
    }

    pub(crate) async fn connect_and_load(
        &self,
        device_id: &str,
        media: CastMediaDescriptor,
    ) -> Result<CastSnapshotDto, CastErrorDto> {
        self.connect_and_load_with(device_id, move |_, _| Ok(media)).await
    }

    /// Reload the active receiver without tearing down its transport first. This is used for
    /// playlist navigation while casting: the new media gets a fresh Core session ID and lease,
    /// while a failed descriptor/load leaves the existing cast session available for rollback.
    pub(crate) async fn reload_active_with<F>(
        &self,
        guard: CastLoadGuard<'_>,
        create_media: F,
    ) -> Result<Option<CastSnapshotDto>, CastLoadError>
    where
        F: FnOnce(&str, &CastDeviceDto) -> Result<CastMediaDescriptor, CastErrorDto>,
    {
        let _control = self.begin_receiver_control().await;
        if !guard.can_begin_receiver_load()
            || self.disconnect_pending()
            || (guard.is_automatic() && self.playback_control_pending())
        {
            return Ok(None);
        }
        let (old_session_id, device, adapter, adapter_session) = {
            let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let active = state.active.as_ref().ok_or_else(|| {
                error(CastErrorCodeDto::CommandFailed, "no active cast session", None)
            })?;
            let adapter_session = active.adapter_session.clone().ok_or_else(|| {
                error(
                    CastErrorCodeDto::CommandFailed,
                    "cast session is not connected",
                    Some(&active.device.id),
                )
            })?;
            (
                active.session_id.clone(),
                active.device.clone(),
                active.adapter.clone(),
                adapter_session,
            )
        };
        let new_session_id = uuid::Uuid::new_v4().to_string();
        let media = create_media(&new_session_id, &device)?;
        let status = match adapter.load(&adapter_session, &media, guard).await {
            Ok(Some(status)) => status,
            Err(CastLoadError::ReceiverStateChanged(status)) => {
                crate::media_gateway::revoke_cast_media_session(&new_session_id);
                self.apply_status(&old_session_id, status);
                return Ok(None);
            }
            skipped_or_failed => {
                crate::media_gateway::revoke_cast_media_session(&new_session_id);
                return skipped_or_failed.map(|_| None);
            }
        };
        if !self.publish_if_current(&old_session_id, |state, active| {
            state.phase = status.phase.clone();
            active.session_id = new_session_id.clone();
            active.progress = Default::default();
            active.progress.observe(&status, None);
            active.status = status;
            active.media_title = media.title.clone();
            active.source_duration = media.duration;
            active.pause_requested = false;
        }) {
            crate::media_gateway::revoke_cast_media_session(&new_session_id);
            return Err(CastLoadError::ReceiverMayHaveChanged(stale_session_error(&device.id)));
        }
        crate::media_gateway::revoke_cast_media_session(&old_session_id);
        Ok(Some(self.current_snapshot()))
    }

    pub(crate) async fn connect_and_load_with<F>(
        &self,
        device_id: &str,
        create_media: F,
    ) -> Result<CastSnapshotDto, CastErrorDto>
    where
        F: FnOnce(&str, &CastDeviceDto) -> Result<CastMediaDescriptor, CastErrorDto>,
    {
        let (device, adapter) = self.device_and_adapter(device_id)?;
        let _control = self.begin_receiver_control().await;
        let session_id = uuid::Uuid::new_v4().to_string();
        let outbound = match &self.local_receiver {
            Some(receiver) => Some(receiver.try_outbound().ok_or_else(|| error(
                CastErrorCodeDto::LoadFailed, "stop receiving before casting to another device", Some(device_id),
            ))?),
            None => None,
        };
        let replaced_session = self.begin_session(session_id.clone(), device.clone(), adapter.clone(), outbound);
        if let Some(replaced_session) = replaced_session {
            if let Err(error) = Self::release_active_session(replaced_session, SessionCleanup::Disconnect).await {
                log::debug!("Replaced session cleanup failed: {}", error.message);
            }
        }

        let adapter_session = match adapter.connect(&device).await {
            Ok(session) => session,
            Err(error) => return Err(self.fail_session(&session_id, error).await),
        };
        if !self.install_adapter_session(&session_id, adapter_session.clone()) {
            let _ = adapter.disconnect(&adapter_session).await;
            return Err(stale_session_error(&device.id));
        }
        let media = match create_media(&session_id, &device) {
            Ok(media) => media,
            Err(error) => return Err(self.fail_session(&session_id, error).await),
        };
        self.publish_if_current(&session_id, |state, active| {
            state.phase = CastPhaseDto::Loading;
            active.status = empty_status(CastPhaseDto::Loading);
            active.media_title = media.title.clone();
            active.source_duration = media.duration;
        });

        let status = match adapter.load(&adapter_session, &media, CastLoadGuard::UNGUARDED).await {
            Ok(Some(status)) => status,
            skipped_or_failed => {
                let error = skipped_or_failed.err().map(CastLoadError::into_error).unwrap_or_else(|| {
                    error(CastErrorCodeDto::LoadFailed, "receiver did not start casting", Some(device_id))
                });
                return Err(self.fail_session(&session_id, error).await);
            }
        };
        if !self.apply_status(&session_id, status) {
            let _ = adapter.disconnect(&adapter_session).await;
            return Err(stale_session_error(&device.id));
        }
        Ok(self.current_snapshot())
    }

    pub(crate) async fn command(
        &self,
        command: CastProtocolCommand,
    ) -> Result<CastSnapshotDto, CastErrorDto> {
        let _control = self.begin_receiver_control().await;
        let (session_id, device_id, adapter, adapter_session) = self.active_adapter_session()?;
        if matches!(
            &command,
            CastProtocolCommand::Play
                | CastProtocolCommand::Pause
                | CastProtocolCommand::Stop
                | CastProtocolCommand::SeekAbsolute { .. }
                | CastProtocolCommand::SeekRelative { .. }
        ) {
            self.playback_control_revision.fetch_add(1, Ordering::AcqRel);
        }
        let status = match adapter.command(&adapter_session, command.clone()).await {
            Ok(status) => status,
            Err(error) => return Err(self.fail_session(&session_id, error).await),
        };
        if !self.apply_control_status(&session_id, status, Some(command)) {
            return Err(stale_session_error(&device_id));
        }
        Ok(self.current_snapshot())
    }

    pub(crate) async fn refresh_status(&self) -> Result<CastSnapshotDto, CastErrorDto> {
        let initial = self.current_snapshot();
        let session_id = initial.session_id.ok_or_else(|| {
            error(CastErrorCodeDto::CommandFailed, "no active cast session", None)
        })?;
        if let Some((snapshot, _)) = self.refresh_status_for(&session_id).await? {
            return Ok(snapshot);
        }
        let current = self.current_snapshot();
        if current.session_id.as_deref() != Some(session_id.as_str()) {
            let device_id = initial.device.as_ref().map(|device| device.id.as_str()).unwrap_or("");
            return Err(stale_session_error(device_id));
        }
        Ok(current)
    }

    /// A status request releases the operation lock during I/O. Before publishing, it checks
    /// that no receiver control or newer poll has superseded the result.
    pub(crate) async fn refresh_status_for(
        &self,
        session_id: &str,
    ) -> Result<Option<(CastSnapshotDto, u64)>, CastErrorDto> {
        let (adapter, adapter_session, control_revision, poll) = {
            let Ok(mut operations) = self.receiver_operations.try_lock() else {
                return Ok(None);
            };
            if self.current_snapshot().session_id.as_deref() != Some(session_id) {
                return Ok(None);
            }
            let (_, _, adapter, adapter_session) = self.active_adapter_session()?;
            operations.next_status_poll += 1;
            (
                adapter,
                adapter_session,
                operations.control_revision,
                operations.next_status_poll,
            )
        };
        let status = adapter.status(&adapter_session).await;
        let Ok(mut operations) = self.receiver_operations.try_lock() else {
            return Ok(None);
        };
        if operations.control_revision != control_revision || operations.latest_status_poll >= poll {
            return Ok(None);
        }
        operations.latest_status_poll = poll;
        let status = status?;
        let renew_lease = keeps_media_lease_alive(&status);
        if !self.apply_status(session_id, status) {
            return Ok(None);
        }
        if renew_lease {
            crate::media_gateway::renew_cast_media_session(session_id);
        }
        let playback_revision = self.playback_control_revision.load(Ordering::Acquire);
        Ok(Some((self.current_snapshot(), playback_revision)))
    }

    pub(crate) async fn disconnect_after_failure(
        &self,
        session_id: &str,
        failure: CastErrorDto,
        still_failed: impl FnOnce() -> bool,
    ) -> Option<CastSnapshotDto> {
        let _control = self.begin_receiver_control().await;
        // A new GET or user command can supersede a failure while we wait.
        if !still_failed() {
            return None;
        }
        let cleanup = if failure.code == CastErrorCodeDto::MediaUnavailable {
            // Verify receiver ownership before stopping a broken stream.
            SessionCleanup::RollbackLoad
        } else {
            SessionCleanup::Disconnect
        };
        let active = {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active.as_ref().map(|active| active.session_id.as_str()) != Some(session_id) {
                return None;
            }
            let active = state.active.take();
            state.phase = CastPhaseDto::Disconnected;
            state.last_error = Some(failure);
            state.revision = state.revision.saturating_add(1);
            self.snapshot_sender.send_replace(state.snapshot());
            active
        };
        if let Some(active) = active {
            if let Err(error) = Self::release_active_session(active, cleanup).await {
                log::debug!("Receiver cleanup after cast failure failed: {}", error.message);
            }
        }
        Some(self.current_snapshot())
    }

    pub(crate) async fn disconnect(&self) -> Result<CastSnapshotDto, CastErrorDto> {
        self.end_session(SessionCleanup::Disconnect).await
    }

    pub(crate) async fn rollback_failed_load(&self) -> Result<CastSnapshotDto, CastErrorDto> {
        self.end_session(SessionCleanup::RollbackLoad).await
    }

    async fn end_session(&self, cleanup: SessionCleanup) -> Result<CastSnapshotDto, CastErrorDto> {
        let _control = self.begin_receiver_control().await;
        let active = {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let active = state.active.take();
            if active.is_some() {
                state.phase = CastPhaseDto::Idle;
                state.last_error = None;
                state.revision = state.revision.saturating_add(1);
                self.snapshot_sender.send_replace(state.snapshot());
            }
            active
        };
        let Some(active) = active else {
            return Ok(self.current_snapshot());
        };
        Self::release_active_session(active, cleanup).await?;
        Ok(self.current_snapshot())
    }

    async fn begin_receiver_control(&self) -> AsyncMutexGuard<'_, ReceiverOperations> {
        let mut operations = self.receiver_operations.lock().await;
        operations.control_revision += 1;
        operations
    }

    pub(crate) fn validate_target(&self, device_id: &str) -> Result<(), CastErrorDto> {
        self.device_and_adapter(device_id).map(|_| ())
    }

    fn device_and_adapter(
        &self,
        device_id: &str,
    ) -> Result<(CastDeviceDto, Arc<dyn CastProtocolAdapter>), CastErrorDto> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let device = state
            .devices
            .iter()
            .find(|device| device.id == device_id)
            .cloned()
            .ok_or_else(|| error(CastErrorCodeDto::DeviceUnsupported, "cast device is unavailable", Some(device_id)))?;
        let adapter = self
            .adapters
            .iter()
            .find(|adapter| adapter.protocol() == device.protocol)
            .cloned()
            .ok_or_else(|| error(CastErrorCodeDto::DeviceUnsupported, "cast protocol is unavailable", Some(device_id)))?;
        Ok((device, adapter))
    }

    fn active_adapter_session(
        &self,
    ) -> Result<(String, String, Arc<dyn CastProtocolAdapter>, CastAdapterSession), CastErrorDto> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let active = state.active.as_ref().ok_or_else(|| {
            error(CastErrorCodeDto::CommandFailed, "no active cast session", None)
        })?;
        let adapter_session = active.adapter_session.clone().ok_or_else(|| {
            error(CastErrorCodeDto::CommandFailed, "cast session is not connected", Some(&active.device.id))
        })?;
        Ok((
            active.session_id.clone(),
            active.device.id.clone(),
            active.adapter.clone(),
            adapter_session,
        ))
    }

    fn install_adapter_session(&self, session_id: &str, adapter_session: CastAdapterSession) -> bool {
        self.publish_if_current(session_id, |_, active| active.adapter_session = Some(adapter_session))
    }

    fn begin_session(
        &self,
        session_id: String,
        device: CastDeviceDto,
        adapter: Arc<dyn CastProtocolAdapter>,
        outbound: Option<crate::cast_receiver::Outbound>,
    ) -> Option<ActiveCastSession> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let replaced_session = state.active.replace(ActiveCastSession {
            _outbound: outbound,
            session_id,
            device,
            adapter,
            adapter_session: None,
            media_title: None,
            source_duration: None,
            pause_requested: false,
            progress: Default::default(),
            status: empty_status(CastPhaseDto::Connecting),
        });
        state.phase = CastPhaseDto::Connecting;
        state.last_error = None;
        state.revision = state.revision.saturating_add(1);
        self.snapshot_sender.send_replace(state.snapshot());
        replaced_session
    }

    async fn release_active_session(active: ActiveCastSession, cleanup: SessionCleanup) -> Result<(), CastErrorDto> {
        crate::media_gateway::revoke_cast_media_session(&active.session_id);
        if let Some(adapter_session) = active.adapter_session {
            match cleanup {
                SessionCleanup::Disconnect => active.adapter.disconnect(&adapter_session).await?,
                SessionCleanup::RollbackLoad => active.adapter.rollback_load(&adapter_session).await?,
            }
        }
        Ok(())
    }

    fn apply_status(&self, session_id: &str, status: CastReceiverStatus) -> bool {
        self.apply_control_status(session_id, status, None)
    }

    fn apply_control_status(
        &self,
        session_id: &str,
        status: CastReceiverStatus,
        command: Option<CastProtocolCommand>,
    ) -> bool {
        self.publish_if_current(session_id, |state, active| {
            state.phase = status.phase.clone();
            match &command {
                Some(CastProtocolCommand::Pause | CastProtocolCommand::Stop) => active.pause_requested = true,
                Some(CastProtocolCommand::Play) => active.pause_requested = false,
                _ => {}
            }
            active.progress.observe(&status, command);
            active.status = status;
        })
    }

    async fn fail_session(&self, session_id: &str, failure: CastErrorDto) -> CastErrorDto {
        let active = {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if !state.active.as_ref().is_some_and(|active| active.session_id == session_id) {
                return failure;
            }
            // Reject late status replies immediately, but retain the outbound
            // role through adapter cleanup.
            let active = state.active.take();
            state.phase = CastPhaseDto::Error;
            state.last_error = Some(failure.clone());
            state.revision = state.revision.saturating_add(1);
            self.snapshot_sender.send_replace(state.snapshot());
            active
        };
        if let Some(active) = active {
            let _ = Self::release_active_session(active, SessionCleanup::Disconnect).await;
        }
        failure
    }

    fn publish_if_current(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut CastingState, &mut ActiveCastSession),
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(mut active) = state.active.take() else {
            return false;
        };
        if active.session_id != session_id {
            state.active = Some(active);
            return false;
        }
        update(&mut state, &mut active);
        state.active = Some(active);
        state.revision = state.revision.saturating_add(1);
        self.snapshot_sender.send_replace(state.snapshot());
        true
    }

    fn publish_discovery(&self, update: impl FnOnce(&mut CastingState) -> bool) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !update(&mut state) {
            return;
        }
        state.revision = state.revision.saturating_add(1);
        self.snapshot_sender.send_replace(state.snapshot());
    }
}

fn keeps_media_lease_alive(status: &CastReceiverStatus) -> bool {
    use super::DlnaMediaStatus;
    matches!(status.phase, CastPhaseDto::Playing | CastPhaseDto::Buffering | CastPhaseDto::Paused)
        && !status.media_replaced
        && !status.ended_naturally
        && matches!(
            status.dlna_media_status,
            DlnaMediaStatus::CurrentMedia | DlnaMediaStatus::Unconfirmed | DlnaMediaStatus::PositionUnavailable
        )
}

fn empty_status(phase: CastPhaseDto) -> CastReceiverStatus {
    CastReceiverStatus {
        phase,
        position: None,
        duration: None,
        volume: None,
        muted: None,
        seekable: false,
        ended_naturally: false,
        media_replaced: false,
        dlna_media_status: Default::default(),
        observed_at: None,
    }
}

fn error(code: CastErrorCodeDto, message: &str, device_id: Option<&str>) -> CastErrorDto {
    CastErrorDto {
        code,
        message: message.to_string(),
        device_id: device_id.map(str::to_string),
    }
}

fn stale_session_error(device_id: &str) -> CastErrorDto {
    error(
        CastErrorCodeDto::CommandFailed,
        "cast session was replaced by a newer selection",
        Some(device_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::casting::fixture;
    use futures_util::future::BoxFuture;
    use soia_protocol::{CastCapabilitiesDto, CastProtocolDto};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    struct DeferredResponse {
        started: oneshot::Sender<()>,
        response: oneshot::Receiver<Result<CastReceiverStatus, CastErrorDto>>,
    }

    impl DeferredResponse {
        async fn receive(self) -> Result<CastReceiverStatus, CastErrorDto> {
            self.started.send(()).unwrap();
            self.response.await.unwrap()
        }
    }

    #[derive(Default)]
    struct FakeAdapter {
        protocol: Option<CastProtocolDto>,
        disconnects: AtomicUsize,
        rollbacks: AtomicUsize,
        fail_commands: bool,
        fail_status: bool,
        load_veto: Mutex<Option<CastReceiverStatus>>,
        deferred_discovery: Mutex<Option<oneshot::Receiver<Result<Vec<CastDeviceDto>, CastErrorDto>>>>,
        deferred_load_confirmation: Mutex<Option<DeferredResponse>>,
        deferred_command: Mutex<Option<DeferredResponse>>,
        deferred_status: Mutex<Option<DeferredResponse>>,
    }

    fn device(id: &str) -> CastDeviceDto {
        CastDeviceDto {
            id: id.to_string(),
            protocol: CastProtocolDto::Dlna,
            name: format!("Receiver {id}"),
            model_name: None,
            address: "192.0.2.20".to_string(),
            capabilities: CastCapabilitiesDto {
                play: true,
                pause: true,
                seek: true,
                stop: true,
                volume: true,
            },
            last_seen_at: 1,
        }
    }

    fn receiver_status(phase: CastPhaseDto, position: f64) -> CastReceiverStatus {
        CastReceiverStatus {
            phase,
            position: Some(position),
            duration: Some(60.0),
            volume: Some(25.0),
            muted: Some(false),
            seekable: true,
            ended_naturally: false,
            media_replaced: false,
            dlna_media_status: Default::default(),
            observed_at: None,
        }
    }

    #[test]
    fn only_live_receiver_states_keep_the_media_lease_alive() {
        for phase in [CastPhaseDto::Playing, CastPhaseDto::Buffering, CastPhaseDto::Paused] {
            let mut sample = receiver_status(phase, 10.0);
            assert!(keeps_media_lease_alive(&sample));
            sample.media_replaced = true;
            assert!(!keeps_media_lease_alive(&sample));
            sample.media_replaced = false;
            sample.ended_naturally = true;
            assert!(!keeps_media_lease_alive(&sample));
        }
        for phase in [CastPhaseDto::Stopped, CastPhaseDto::Disconnected, CastPhaseDto::Error] {
            assert!(!keeps_media_lease_alive(&receiver_status(phase, 10.0)));
        }
        let mut sample = receiver_status(CastPhaseDto::Playing, 10.0);
        sample.dlna_media_status = crate::casting::DlnaMediaStatus::TransportError;
        assert!(!keeps_media_lease_alive(&sample));
    }

    impl CastProtocolAdapter for FakeAdapter {
        fn protocol(&self) -> soia_protocol::CastProtocolDto { self.protocol.clone().unwrap_or(CastProtocolDto::Dlna) }

        fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>> {
            Box::pin(async move {
                let deferred = self.deferred_discovery.lock().unwrap().take();
                if let Some(response) = deferred {
                    return response.await.unwrap();
                }
                Ok(["device-a", "device-b"].map(|id| CastDeviceDto {
                    protocol: self.protocol(), ..device(id)
                }).to_vec())
            })
        }

        fn connect<'a>(
            &'a self,
            device: &'a CastDeviceDto,
        ) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>> {
            Box::pin(async move {
                Ok(CastAdapterSession {
                    id: format!("remote-{}", device.id),
                    device_id: device.id.clone(),
                })
            })
        }

        fn load<'a>(
            &'a self,
            _session: &'a CastAdapterSession,
            _media: &'a CastMediaDescriptor,
            guard: CastLoadGuard<'a>,
        ) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>> {
            Box::pin(async move {
                let deferred = self.deferred_load_confirmation.lock().unwrap().take();
                if let Some(deferred) = deferred {
                    let status = deferred.receive().await?;
                    return Ok(guard.can_begin_receiver_load().then_some(status));
                }
                if !guard.can_begin_receiver_load() {
                    return Ok(None);
                }
                if let Some(status) = self.load_veto.lock().unwrap().take() {
                    return Err(CastLoadError::ReceiverStateChanged(status));
                }
                Ok(Some(receiver_status(CastPhaseDto::Playing, 12.0)))
            })
        }

        fn command<'a>(
            &'a self,
            _session: &'a CastAdapterSession,
            command: CastProtocolCommand,
        ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async move {
                let deferred = self.deferred_command.lock().unwrap().take();
                if let Some(deferred) = deferred {
                    return deferred.receive().await;
                }
                if self.fail_commands {
                    return Err(error(
                        CastErrorCodeDto::CommandFailed,
                        "receiver command failed",
                        None,
                    ));
                }
                let phase = match command {
                    CastProtocolCommand::Pause => CastPhaseDto::Paused,
                    _ => CastPhaseDto::Playing,
                };
                Ok(receiver_status(phase, 18.0))
            })
        }

        fn status<'a>(
            &'a self,
            _session: &'a CastAdapterSession,
        ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async move {
                let deferred = self.deferred_status.lock().unwrap().take();
                if let Some(deferred) = deferred {
                    return deferred.receive().await;
                }
                if self.fail_status {
                    return Err(error(
                        CastErrorCodeDto::DeviceDisconnected,
                        "receiver did not answer status request",
                        None,
                    ));
                }
                Ok(receiver_status(CastPhaseDto::Playing, 20.0))
            })
        }

        fn disconnect<'a>(
            &'a self,
            _session: &'a CastAdapterSession,
        ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
            Box::pin(async move {
                self.disconnects.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        }

        fn rollback_load<'a>(
            &'a self,
            _session: &'a CastAdapterSession,
        ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
            Box::pin(async move {
                self.rollbacks.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    fn media() -> CastMediaDescriptor {
        CastMediaDescriptor {
            url: "http://192.0.2.1:39002/cast/test/media".to_string(),
            title: Some("Test media".to_string()),
            mime_type: Some("video/mp4".to_string()),
            duration: Some(60.0),
            position: 0.0,
        }
    }

    #[tokio::test]
    async fn cast_receiver_filters_only_own_udn_and_stays_offline_until_disconnect() {
        let receiver = crate::cast_receiver::Receiver::test_receiver("uuid:own");
        let adapter = Arc::new(FakeAdapter::default());
        let (tx, rx) = oneshot::channel();
        *adapter.deferred_discovery.lock().unwrap() = Some(rx);
        let local = CastDeviceDto { name: "Soia".to_string(), ..device("UUID:OWN") };
        let peer = CastDeviceDto { name: "Soia".to_string(), ..device("uuid:other") };
        tx.send(Ok(vec![local, peer])).unwrap();
        let service = CastingService::new(vec![adapter]).with_local_receiver(receiver.clone());
        let found = service.discover().await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "uuid:other");
        assert!(!receiver.test_sending());
        service.connect_and_load("uuid:other", media()).await.unwrap();
        assert!(receiver.test_sending());
        service.command(CastProtocolCommand::Stop).await.unwrap();
        assert!(receiver.test_sending());
        service.disconnect().await.unwrap();
        assert!(!receiver.test_sending());
    }

    #[tokio::test]
    async fn cast_receiver_cancel_before_or_during_source_resolution_releases_preparation() {
        let receiver = crate::cast_receiver::Receiver::test_receiver("uuid:own");
        let service = CastingService::new(vec![]);
        for before_poll in [true, false] {
            let revision = service.disconnect_request_revision().unwrap();
            let preparing = receiver.try_outbound().unwrap();
            let mut resolve = Box::pin(async {
                let _guard = preparing;
                service.disconnected_since(revision).await;
            });
            if !before_poll { assert!(futures_util::poll!(resolve.as_mut()).is_pending()); }
            assert!(receiver.test_sending());
            drop(service.begin_disconnect_request());
            timeout(Duration::from_secs(1), resolve).await.unwrap();
            assert!(!receiver.test_sending());
        }
    }

    #[tokio::test]
    async fn cast_receiver_preserves_outbound_role_across_protocols_switches_and_rollback() {
        for protocol in [CastProtocolDto::Dlna, CastProtocolDto::Chromecast] {
            let receiver = crate::cast_receiver::Receiver::test_receiver("uuid:own");
            let adapter = Arc::new(FakeAdapter { protocol: Some(protocol), ..Default::default() });
            let service = CastingService::new(vec![adapter]).with_local_receiver(receiver.clone());
            service.discover().await.unwrap();
            assert!(!receiver.test_sending());
            let preparing = receiver.try_outbound().unwrap();
            service.connect_and_load("device-a", media()).await.unwrap();
            drop(preparing);
            service.command(CastProtocolCommand::Pause).await.unwrap();
            assert!(receiver.test_sending());
            let old = service.current_snapshot().session_id.unwrap();
            service.connect_and_load("device-b", media()).await.unwrap();
            assert!(!service.apply_status(&old, receiver_status(CastPhaseDto::Stopped, 0.0)));
            assert!(receiver.test_sending());
            service.command(CastProtocolCommand::Stop).await.unwrap();
            assert!(receiver.test_sending());
            service.disconnect().await.unwrap();
            assert!(!receiver.test_sending());
            let pending = receiver.try_outbound().unwrap();
            assert!(service.connect_and_load_with("device-a", |_, _| {
                Err(error(CastErrorCodeDto::LoadFailed, "fixture", None))
            }).await.is_err());
            assert!(receiver.test_sending());
            drop(pending);
            assert!(!receiver.test_sending());
        }
    }

    #[tokio::test]
    async fn remux_autoplay_uses_the_current_source_and_respects_explicit_pause() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let episode = CastMediaDescriptor { duration: Some(686.004), ..media() };
        let id = service.connect_and_load("device-a", episode).await.unwrap().session_id.unwrap();
        service.apply_status(&id, CastReceiverStatus {
            duration: Some(0.0), ..receiver_status(CastPhaseDto::Paused, 685.0)
        });
        assert_eq!(service.remux_autoplay_duration(&id), Some(686.004));
        service.command(CastProtocolCommand::Pause).await.unwrap();
        service.command(CastProtocolCommand::SetVolume { volume: 40.0 }).await.unwrap();
        service.command(CastProtocolCommand::SeekAbsolute { position: 685.0 }).await.unwrap();
        service.apply_status(&id, receiver_status(CastPhaseDto::Playing, 685.0));
        assert_eq!(service.remux_autoplay_duration(&id), None);
        service.command(CastProtocolCommand::Play).await.unwrap();
        assert_eq!(service.remux_autoplay_duration(&id), Some(686.004));
        service.command(CastProtocolCommand::Pause).await.unwrap();
        let next = service.reload_active_with(CastLoadGuard::UNGUARDED, |_, _| Ok(media())).await.unwrap().unwrap();
        assert_eq!(service.remux_autoplay_duration(&next.session_id.unwrap()), Some(60.0));
        assert_eq!(service.remux_autoplay_duration(&id), None);
        let unknown = service.reload_active_with(CastLoadGuard::UNGUARDED, |_, _| {
            Ok(CastMediaDescriptor { duration: None, ..media() })
        }).await.unwrap().unwrap();
        assert_eq!(service.remux_autoplay_duration(&unknown.session_id.unwrap()), None);
    }

    #[tokio::test]
    async fn fake_adapter_drives_discovery_session_and_controls() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        assert_eq!(service.discover().await.unwrap().len(), 2);
        let loaded = service.connect_and_load("device-a", media()).await.unwrap();
        assert_eq!(loaded.phase, CastPhaseDto::Playing);
        assert_eq!(loaded.device.unwrap().id, "device-a");
        assert_eq!(loaded.position, 12.0);

        let paused = service.command(CastProtocolCommand::Pause).await.unwrap();
        assert_eq!(paused.phase, CastPhaseDto::Paused);
        assert_eq!(paused.position, 18.0);
        assert!(paused.revision > loaded.revision);

        assert_eq!(service.disconnect().await.unwrap().phase, CastPhaseDto::Idle);
    }

    #[tokio::test]
    async fn isolated_clock_resets_and_invalid_samples_do_not_rewind_resume_or_hide_eof_evidence() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let session = service.connect_and_load("device-a", media()).await.unwrap().session_id.unwrap();
        let sample = |phase, position| CastReceiverStatus {
            duration: Some(686.0), ..receiver_status(phase, position)
        };
        assert!(service.apply_status(&session, sample(CastPhaseDto::Playing, 461.0)));
        for invalid in [
            sample(CastPhaseDto::Playing, 7.0),
            sample(CastPhaseDto::Stopped, 7.0),
            sample(CastPhaseDto::Stopped, 0.0),
            sample(CastPhaseDto::Buffering, 0.0),
            sample(CastPhaseDto::Playing, f64::NAN),
            sample(CastPhaseDto::Playing, -1.0),
            sample(CastPhaseDto::Playing, 900.0),
            CastReceiverStatus { media_replaced: true, ..receiver_status(CastPhaseDto::Stopped, 20.0) },
            CastReceiverStatus { dlna_media_status: crate::casting::DlnaMediaStatus::TransportError,
                ..sample(CastPhaseDto::Playing, 520.0) },
            empty_status(CastPhaseDto::Paused),
        ] {
            assert!(service.apply_status(&session, invalid));
            let (snapshot, position) = service.current_snapshot_with_position();
            assert_eq!(position, Some(461.0));
            assert_eq!((snapshot.position, snapshot.duration), (461.0, 686.0));
        }
        assert!(service.apply_status(&session, sample(CastPhaseDto::Playing, 7.0)));
        let (_, raw) = service.current_receiver_sample();
        assert_eq!(raw.unwrap().position, Some(7.0));
        assert_eq!(service.current_snapshot().position, 461.0);
        assert!(service.apply_status(&session, sample(CastPhaseDto::Playing, 462.0)));
        assert_eq!(service.current_snapshot().position, 462.0);
        for position in [0.0, 0.0, 7.0] {
            assert!(service.apply_status(&session, sample(CastPhaseDto::Playing, position)));
            assert_eq!(service.current_snapshot().position, 462.0);
        }
        assert!(service.apply_status(&session, sample(CastPhaseDto::Playing, 8.0)));
        assert_eq!(service.current_snapshot().position, 8.0);
    }

    #[tokio::test]
    async fn explicit_seek_can_rewind_immediately_or_after_a_positionless_confirmation() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let session = service.connect_and_load("device-a", media()).await.unwrap().session_id.unwrap();
        service.apply_status(&session, receiver_status(CastPhaseDto::Playing, 52.0));
        let snapshot = service.command(CastProtocolCommand::SeekRelative { seconds: -34.0 }).await.unwrap();
        assert_eq!(snapshot.position, 18.0);
        service.apply_control_status(&session, empty_status(CastPhaseDto::Paused),
            Some(CastProtocolCommand::SeekAbsolute { position: 0.0 }));
        assert_eq!(service.current_snapshot().position, 18.0);
        service.apply_status(&session, receiver_status(CastPhaseDto::Paused, 0.0));
        assert_eq!(service.current_snapshot_with_position().1, Some(0.0));
        service.apply_status(&session, receiver_status(CastPhaseDto::Stopped, 0.0));
        assert_eq!(service.current_snapshot_with_position().1, Some(0.0));
    }

    #[tokio::test]
    async fn seek_to_zero_waits_for_a_stable_clock_through_buffering_and_missing_positions() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let session = service.connect_and_load("device-a", media()).await.unwrap().session_id.unwrap();
        let sample = |phase, position| CastReceiverStatus {
            duration: Some(686.0), ..receiver_status(phase, position)
        };
        service.apply_status(&session, sample(CastPhaseDto::Paused, 461.0));
        service.apply_control_status(&session, sample(CastPhaseDto::Buffering, 0.0),
            Some(CastProtocolCommand::SeekAbsolute { position: 0.0 }));
        for transient in [
            empty_status(CastPhaseDto::Buffering),
            empty_status(CastPhaseDto::Paused),
            sample(CastPhaseDto::Paused, 461.0),
            sample(CastPhaseDto::Stopped, 0.0),
            sample(CastPhaseDto::Buffering, 0.0),
        ] {
            service.apply_status(&session, transient);
            assert_eq!(service.current_snapshot_with_position().1, Some(461.0));
        }
        assert_eq!(service.current_receiver_sample().1.unwrap().position, Some(0.0));
        service.apply_status(&session, sample(CastPhaseDto::Paused, 0.0));
        assert_eq!(service.current_snapshot_with_position().1, Some(0.0));
        // Consumed confirmation must not authorize a later unrelated reset.
        service.apply_status(&session, sample(CastPhaseDto::Playing, 30.0));
        service.apply_status(&session, sample(CastPhaseDto::Paused, 0.0));
        assert_eq!(service.current_snapshot_with_position().1, Some(30.0));
    }

    #[tokio::test]
    async fn a_new_seek_or_expiry_cancels_an_unconfirmed_rewind() {
        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let session = service.connect_and_load("device-a", media()).await.unwrap().session_id.unwrap();
        let start = std::time::Instant::now();
        let at = |seconds, position| CastReceiverStatus {
            observed_at: Some(start + Duration::from_secs(seconds)),
            ..receiver_status(CastPhaseDto::Paused, position)
        };
        service.apply_control_status(&session, at(0, 12.0), Some(CastProtocolCommand::SeekAbsolute { position: 0.0 }));
        service.apply_control_status(&session, at(1, 12.0), Some(CastProtocolCommand::SeekAbsolute { position: 5.0 }));
        service.apply_status(&session, at(2, 0.0));
        assert_eq!(service.current_snapshot().position, 12.0);
        service.apply_status(&session, at(3, 5.0));
        assert_eq!(service.current_snapshot().position, 5.0);
        service.apply_control_status(&session, at(4, 5.0), Some(CastProtocolCommand::SeekRelative { seconds: -5.0 }));
        for seconds in [24, 25] {
            service.apply_status(&session, at(seconds, 0.0));
            assert_eq!(service.current_snapshot_with_position().1, Some(5.0));
        }
    }

    #[tokio::test]
    async fn rollback_retires_the_cast_through_the_adapters_load_cleanup() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        service.connect_and_load("device-a", media()).await.unwrap();

        let snapshot = service.rollback_failed_load().await.unwrap();
        assert_eq!(snapshot.phase, CastPhaseDto::Idle);
        assert!(snapshot.session_id.is_none());
        assert_eq!(adapter.rollbacks.load(Ordering::Relaxed), 1);
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn reload_active_allocates_a_new_cast_session_and_keeps_transport() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        let first = service.connect_and_load("device-a", media()).await.unwrap();
        let first_session_id = first.session_id.clone().unwrap();
        service.apply_status(&first_session_id, receiver_status(CastPhaseDto::Playing, 54.0));

        let second = service
            .reload_active_with(CastLoadGuard::UNGUARDED, |session_id, _| {
                let mut descriptor = media();
                descriptor.title = Some(format!("next-{session_id}"));
                Ok(descriptor)
            })
            .await
            .unwrap()
            .unwrap();

        assert_ne!(second.session_id.as_deref(), Some(first_session_id.as_str()));
        assert_eq!(second.position, 12.0);
        assert_eq!(service.current_snapshot_with_position().1, Some(12.0));
        assert_eq!(second.device.as_ref().map(|device| device.id.as_str()), Some("device-a"));
        assert!(second.media_title.as_deref().is_some_and(|title| title.starts_with("next-")));
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn receiver_load_skipped_after_descriptor_preparation_keeps_the_current_session() {
        use std::sync::atomic::AtomicBool;

        let service = CastingService::new(vec![Arc::new(FakeAdapter::default())]);
        service.discover().await.unwrap();
        let first = service.connect_and_load("device-a", media()).await.unwrap();
        let current = AtomicBool::new(true);
        let is_current = || current.load(Ordering::Acquire);
        let next = service
            .reload_active_with(CastLoadGuard::new(true, &is_current), |_, _| {
                current.store(false, Ordering::Release);
                Ok(media())
            })
            .await
            .unwrap();

        assert!(next.is_none());
        assert_eq!(service.current_snapshot().session_id, first.session_id);
    }

    #[tokio::test]
    async fn receiver_veto_replaces_old_end_evidence_without_loading_the_next_source() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        let first = service.connect_and_load("device-a", media()).await.unwrap();
        let session_id = first.session_id.as_deref().unwrap();
        let mut finished = receiver_status(CastPhaseDto::Stopped, 60.0);
        finished.ended_naturally = true;
        assert!(service.apply_status(session_id, finished));
        *adapter.load_veto.lock().unwrap() = Some(receiver_status(CastPhaseDto::Playing, 0.0));

        let reloaded = service.reload_active_with(CastLoadGuard::new(true, &|| true), |_, _| Ok(media())).await.unwrap();
        assert!(reloaded.is_none());
        let (snapshot, sample) = service.current_receiver_sample();
        assert_eq!(snapshot.session_id, first.session_id);
        let sample = sample.unwrap();
        assert_eq!(sample.phase, CastPhaseDto::Playing);
        assert_eq!(sample.position, Some(0.0));
        assert!(!sample.ended_naturally);
    }

    #[tokio::test]
    async fn previous_session_status_is_dropped_after_device_switch() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        let first = service.connect_and_load("device-a", media()).await.unwrap();
        let first_session_id = first.session_id.unwrap();
        let second = service.connect_and_load("device-b", media()).await.unwrap();

        assert!(!service.apply_status(&first_session_id, receiver_status(CastPhaseDto::Paused, 1.0)));
        let current = service.current_snapshot();
        assert_eq!(current.session_id, second.session_id);
        assert_eq!(current.device.unwrap().id, "device-b");
        assert_eq!(current.phase, CastPhaseDto::Playing);
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 1);
        assert!(service
            .disconnect_after_failure(
                &first_session_id,
                error(
                    CastErrorCodeDto::DeviceDisconnected,
                    "old receiver stopped responding",
                    Some("device-a"),
                ),
                || true,
            )
            .await
            .is_none());
        assert_eq!(service.current_snapshot().session_id, second.session_id);
    }

    #[tokio::test]
    async fn command_failure_disconnects_the_active_receiver_session() {
        let adapter = Arc::new(FakeAdapter {
            fail_commands: true,
            ..Default::default()
        });
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        service.connect_and_load("device-a", media()).await.unwrap();

        assert!(service.command(CastProtocolCommand::Pause).await.is_err());
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 1);
        assert_eq!(service.current_snapshot().phase, CastPhaseDto::Error);
        assert!(service.current_snapshot().session_id.is_none());
    }

    #[tokio::test]
    async fn delayed_discovery_updates_devices_but_keeps_a_more_recent_control_error() {
        for initially_casting in [true, false] {
            let adapter = Arc::new(FakeAdapter { fail_commands: true, ..Default::default() });
            let service = CastingService::new(vec![adapter.clone()]);
            service.discover().await.unwrap();
            if initially_casting {
                service.connect_and_load("device-a", media()).await.unwrap();
            }
            let (finish_scan, response) = oneshot::channel();
            *adapter.deferred_discovery.lock().unwrap() = Some(response);
            let mut scan = Box::pin(service.discover());
            assert!(futures_util::poll!(&mut scan).is_pending());
            let mut queued_scan = Box::pin(service.discover());
            assert!(futures_util::poll!(&mut queued_scan).is_pending());
            if !initially_casting {
                service.connect_and_load("device-a", media()).await.unwrap();
            }
            let failure = service.command(CastProtocolCommand::Pause).await.unwrap_err();
            let result = if initially_casting {
                Ok(vec![])
            } else {
                Err(error(CastErrorCodeDto::DiscoveryFailed, "delayed scan failure", None))
            };
            finish_scan.send(result).unwrap();
            assert!(scan.await.unwrap().is_empty());
            assert!(service.devices().is_empty());
            assert_eq!(service.current_snapshot().last_error.as_ref(), Some(&failure));
            assert_eq!(queued_scan.await.unwrap().len(), 2);
            let snapshot = service.current_snapshot();
            assert_eq!(snapshot.phase, CastPhaseDto::Error);
            assert_eq!(snapshot.last_error, Some(failure));
            assert!(snapshot.session_id.is_none());
        }
    }

    #[tokio::test]
    async fn opening_the_menu_refreshes_devices_without_acknowledging_a_session_error() {
        let adapter = Arc::new(FakeAdapter { fail_commands: true, ..Default::default() });
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        service.connect_and_load("device-a", media()).await.unwrap();
        let failure = service.command(CastProtocolCommand::Pause).await.unwrap_err();
        let revision = service.current_snapshot().revision;
        let (finish_scan, response) = oneshot::channel();
        *adapter.deferred_discovery.lock().unwrap() = Some(response);
        let mut scan = Box::pin(service.discover_devices(true));
        assert!(futures_util::poll!(&mut scan).is_pending());
        assert_eq!(service.current_snapshot().last_error.as_ref(), Some(&failure));
        finish_scan.send(Ok(vec![device("device-c")])).unwrap();
        assert_eq!(scan.await.unwrap()[0].id, "device-c");
        assert_eq!(service.devices()[0].id, "device-c");
        assert_eq!(service.current_snapshot().revision, revision);
        assert_eq!(service.current_snapshot().last_error, Some(failure));
        service.discover_devices(false).await.unwrap();
        assert_eq!(service.current_snapshot().phase, CastPhaseDto::Idle);
        assert!(service.current_snapshot().last_error.is_none());
    }

    #[tokio::test]
    async fn interrupted_stream_rechecks_the_current_get_and_preserves_a_safe_error() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        let id = service.connect_and_load("device-a", media()).await.unwrap().session_id.unwrap();
        let failure = error(CastErrorCodeDto::MediaUnavailable, "Media stream interrupted", Some("device-a"));
        crate::media_gateway::register_failed_remux_for_test(&id, 8);
        let current = |get| crate::media_gateway::cast_remux_failure(&id) == Some(get);
        assert!(service.disconnect_after_failure(&id, failure.clone(), || current(7)).await.is_none());
        assert_eq!(service.current_snapshot().session_id.as_deref(), Some(id.as_str()));
        assert_eq!(adapter.rollbacks.load(Ordering::Relaxed), 0);

        let disconnected = service.disconnect_after_failure(&id, failure, || current(8)).await.unwrap();
        assert_eq!(disconnected.phase, CastPhaseDto::Disconnected);
        assert!(disconnected.session_id.is_none());
        assert_eq!(disconnected.last_error.unwrap().code, CastErrorCodeDto::MediaUnavailable);
        assert_eq!(adapter.rollbacks.load(Ordering::Relaxed), 1);
        assert!(!current(8));
        service.discover_devices(true).await.unwrap();
        assert_eq!(service.current_snapshot().last_error.unwrap().code, CastErrorCodeDto::MediaUnavailable);
        let next = service.connect_and_load("device-a", media()).await.unwrap();
        assert!(next.last_error.is_none());
    }

    #[tokio::test]
    async fn status_failure_is_retriable_until_the_poll_owner_disconnects_the_session() {
        let adapter = Arc::new(FakeAdapter {
            fail_status: true,
            ..Default::default()
        });
        let service = CastingService::new(vec![adapter.clone()]);
        service.discover().await.unwrap();
        let loaded = service.connect_and_load("device-a", media()).await.unwrap();
        let session_id = loaded.session_id.unwrap();

        assert!(service.refresh_status().await.is_err());
        assert_eq!(service.current_snapshot().phase, CastPhaseDto::Playing);
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 0);

        let disconnected = service
            .disconnect_after_failure(
                &session_id,
                error(
                    CastErrorCodeDto::DeviceDisconnected,
                    "Receiver device-a stopped responding after 3 status checks",
                    Some("device-a"),
                ),
                || true,
            )
            .await
            .unwrap();
        assert_eq!(disconnected.phase, CastPhaseDto::Disconnected);
        assert!(disconnected.session_id.is_none());
        assert_eq!(adapter.disconnects.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn disconnect_intent_remains_pending_while_waiting_for_playback_admission() {
        let service = Arc::new(CastingService::new(vec![Arc::new(FakeAdapter::default())]));
        service.discover().await.unwrap();
        let session_id = service
            .connect_and_load("device-a", media())
            .await
            .unwrap()
            .session_id
            .unwrap();
        let revision = service.playback_control_revision(&session_id).unwrap();
        let queued_navigation = service.disconnect_request_revision();
        let admission = Arc::new(AsyncMutex::new(()));
        let _hold_admission = admission.lock().await;
        let (registered, waiting) = oneshot::channel();
        let disconnect = tokio::spawn({
            let service = Arc::clone(&service);
            let admission = Arc::clone(&admission);
            async move {
                let _request = service.begin_disconnect_request();
                registered.send(()).unwrap();
                let _admission = admission.lock().await;
            }
        });
        waiting.await.unwrap();
        assert!(service.disconnect_pending());
        assert_eq!(service.disconnect_request_revision(), None);
        assert_eq!(service.playback_control_revision(&session_id), Some(revision + 1));
        let retried_load = service.reload_active_with(CastLoadGuard::UNGUARDED, |_, _| {
            panic!("a queued disconnect must prevent preparation of the next cast load");
        }).await.unwrap();
        assert!(retried_load.is_none());

        let overlapping = service.begin_disconnect_request();
        disconnect.abort();
        assert!(disconnect.await.unwrap_err().is_cancelled());
        assert!(service.disconnect_pending());
        drop(overlapping);
        assert!(!service.disconnect_pending());
        assert!(service.disconnect_request_revision().is_some());
        assert_ne!(service.disconnect_request_revision(), queued_navigation);
    }

    #[tokio::test]
    async fn queued_pause_and_seek_veto_an_automatic_load_during_receiver_confirmation() {
        for (command, expected_phase) in [
            (CastProtocolCommand::Pause, CastPhaseDto::Paused),
            (CastProtocolCommand::SeekAbsolute { position: 18.0 }, CastPhaseDto::Playing),
        ] {
            let adapter = Arc::new(FakeAdapter::default());
            let service = CastingService::new(vec![adapter.clone()]);
            service.discover().await.unwrap();
            let loaded = service.connect_and_load("device-a", media()).await.unwrap();
            let session_id = loaded.session_id.as_deref().unwrap();
            let revision = service.playback_control_revision(session_id).unwrap();
            assert!(service.begin_playback_control_request("previous-session").is_none());
            assert_eq!(service.playback_control_revision(session_id), Some(revision));

            let admission = AsyncMutex::new(());
            let (started, wait_for_confirmation) = oneshot::channel();
            let (confirm, response) = oneshot::channel();
            *adapter.deferred_load_confirmation.lock().unwrap() = Some(DeferredResponse { started, response });

            let automatic = async {
                let _admission = admission.lock().await;
                let current = || service.playback_control_revision(session_id) == Some(revision)
                    && !service.playback_control_pending();
                let guard = CastLoadGuard::new(true, &current);
                service.reload_active_with(guard, |_, _| Ok(media())).await.unwrap()
            };
            let manual = async {
                wait_for_confirmation.await.unwrap();
                let _request = service.begin_playback_control_request(session_id).unwrap();
                assert!(service.playback_control_pending());
                assert_ne!(service.playback_control_revision(session_id), Some(revision));
                confirm.send(Ok(receiver_status(CastPhaseDto::Playing, 59.0))).unwrap();
                let _admission = admission.lock().await;
                service.command(command).await.unwrap()
            };

            let (next, controlled) = tokio::join!(automatic, manual);
            assert!(next.is_none());
            assert_eq!(controlled.session_id.as_deref(), Some(session_id));
            assert_eq!(controlled.phase, expected_phase);
            assert!(!service.playback_control_pending());
        }
    }

    #[tokio::test]
    async fn status_sample_from_before_a_seek_cannot_overwrite_the_seek_result() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = Arc::new(CastingService::new(vec![adapter.clone()]));
        service.discover().await.unwrap();
        let session_id = service
            .connect_and_load("device-a", media())
            .await
            .unwrap()
            .session_id
            .unwrap();
        let (started, status_started) = oneshot::channel();
        let (finish_status, response) = oneshot::channel();
        *adapter.deferred_status.lock().unwrap() = Some(DeferredResponse { started, response });
        let poll = tokio::spawn({
            let service = Arc::clone(&service);
            let session_id = session_id.clone();
            async move { service.refresh_status_for(&session_id).await.unwrap() }
        });
        status_started.await.unwrap();

        let seek = timeout(
            Duration::from_secs(1),
            service.command(CastProtocolCommand::SeekAbsolute { position: 18.0 }),
        )
        .await
        .expect("pending status should not block seek")
        .unwrap();
        let mut finished = receiver_status(CastPhaseDto::Stopped, 60.0);
        finished.ended_naturally = true;
        finish_status.send(Ok(finished)).unwrap();

        assert!(poll.await.unwrap().is_none());
        let current = service.current_snapshot();
        assert_eq!(current.revision, seek.revision);
        assert_eq!(current.phase, CastPhaseDto::Playing);
        assert_eq!(current.position, 18.0);
        assert!(!service.active_media_ended_naturally(&session_id));
    }

    #[tokio::test]
    async fn pending_pause_advances_transport_revision_and_blocks_status_polling() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = Arc::new(CastingService::new(vec![adapter.clone()]));
        service.discover().await.unwrap();
        let session_id = service
            .connect_and_load("device-a", media())
            .await
            .unwrap()
            .session_id
            .unwrap();
        let (_, before_pause) = service.refresh_status_for(&session_id).await.unwrap().unwrap();
        let (started, command_started) = oneshot::channel();
        let (finish_command, response) = oneshot::channel();
        *adapter.deferred_command.lock().unwrap() = Some(DeferredResponse { started, response });
        let command = tokio::spawn({
            let service = Arc::clone(&service);
            async move { service.command(CastProtocolCommand::Pause).await.unwrap() }
        });
        command_started.await.unwrap();

        assert_eq!(service.playback_control_revision(&session_id), Some(before_pause + 1));
        let poll = timeout(Duration::from_secs(1), service.refresh_status_for(&session_id))
            .await
            .expect("poll should skip a pending command")
            .unwrap();
        assert!(poll.is_none());
        finish_command.send(Ok(receiver_status(CastPhaseDto::Paused, 20.0))).unwrap();
        assert_eq!(command.await.unwrap().phase, CastPhaseDto::Paused);
        service
            .command(CastProtocolCommand::SetVolume { volume: 30.0 })
            .await
            .unwrap();
        assert_eq!(service.playback_control_revision(&session_id), Some(before_pause + 1));
    }

    #[tokio::test]
    async fn status_error_from_an_older_poll_is_discarded_after_a_newer_sample() {
        let adapter = Arc::new(FakeAdapter::default());
        let service = Arc::new(CastingService::new(vec![adapter.clone()]));
        service.discover().await.unwrap();
        let session_id = service
            .connect_and_load("device-a", media())
            .await
            .unwrap()
            .session_id
            .unwrap();
        let (started, status_started) = oneshot::channel();
        let (finish_status, response) = oneshot::channel();
        *adapter.deferred_status.lock().unwrap() = Some(DeferredResponse { started, response });
        let old_poll = tokio::spawn({
            let service = Arc::clone(&service);
            let session_id = session_id.clone();
            async move { service.refresh_status_for(&session_id).await }
        });
        status_started.await.unwrap();

        let (newer, _) = timeout(Duration::from_secs(1), service.refresh_status_for(&session_id))
            .await
            .expect("pending status should not block a newer poll")
            .unwrap()
            .unwrap();
        finish_status
            .send(Err(error(
                CastErrorCodeDto::DeviceDisconnected,
                "delayed status failure",
                Some("device-a"),
            )))
            .unwrap();

        assert!(old_poll.await.unwrap().unwrap().is_none());
        assert_eq!(service.current_snapshot().revision, newer.revision);
    }

    #[tokio::test]
    async fn development_fixture_adapters_remain_test_only_and_protocol_neutral() {
        let service = CastingService::new(fixture::adapters());
        let devices = service.discover().await.unwrap();

        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|device| device.protocol == CastProtocolDto::Dlna));
        assert!(devices.iter().any(|device| device.protocol == CastProtocolDto::Chromecast));
    }
}
