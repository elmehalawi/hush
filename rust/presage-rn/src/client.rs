//! Signal client implementation wrapping Presage

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures_channel::oneshot;
use futures_util::StreamExt;
use parking_lot::RwLock;
use presage::libsignal_service::configuration::SignalServers;
use presage::libsignal_service::content::{Content, ContentBody};
use presage::libsignal_service::protocol::{Aci, ServiceId};
use presage::libsignal_service::sender::AttachmentSpec;
use presage::libsignal_service::zkgroup::groups::{GroupMasterKey, GroupSecretParams};
use presage::libsignal_service::zkgroup::profiles::ProfileKey;
use presage::manager::Registered;
use presage::model::identity::OnNewIdentity;
use presage::proto::attachment_pointer::AttachmentIdentifier;
use presage::proto::{call_message, receipt_message, sync_message, typing_message, AttachmentPointer, DataMessage, EditMessage, GroupContextV2, Preview, ReceiptMessage, SyncMessage};
use presage::store::{ContentsStore, Thread};
use presage_store_sqlite::SqliteStore;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::call_manager::{HushCallManager, OutgoingSignaling};
use crate::callbacks::{CallEventListener, LinkingCallback, MessageListener};
use crate::error::SignalError;
use crate::expiry::{self, Expiry};
use crate::signaling::{call_message_to_ringrtc, is_hangup_for_self, ringrtc_to_call_message};
use crate::types::{Attachment, CallDirection, CallInfo, Channel, GroupMember, LinkPreview, LinkPreviewData, Mention, Message, MessageStatus, MessageType, Quote, Reaction, ReactionEvent, SessionInfo};
use ringrtc::common::CallId;

type PresageManager = presage::Manager<SqliteStore, Registered>;

/// The main Signal client object
#[derive(uniffi::Object)]
pub struct SignalClient {
    /// The presage manager (None if not linked)
    manager: RwLock<Option<PresageManager>>,
    /// SQLite store path
    store_path: PathBuf,
    /// Data directory (parent of store_path)
    data_dir: PathBuf,
    /// The tokio runtime for async operations
    runtime: tokio::runtime::Runtime,
    /// Flag to stop receiving
    stop_flag: Arc<AtomicBool>,
    /// Our own user ID (set after linking)
    user_id: RwLock<Option<Uuid>>,
    /// Guard to prevent spawning multiple receive threads
    is_receiving: Arc<AtomicBool>,
    /// Per-channel last-read timestamp, persisted to read_state.json
    read_state: Arc<RwLock<HashMap<String, u64>>>,
    /// Shared listener reference for background attachment downloads
    listener: Arc<RwLock<Option<Arc<dyn MessageListener>>>>,
    /// Set of cache keys currently being downloaded (dedup concurrent downloads)
    inflight_downloads: Arc<RwLock<HashSet<String>>>,
    /// Outgoing message timestamps → list of reader UUIDs, persisted to read_receipts.json
    read_receipts: Arc<RwLock<HashMap<u64, Vec<String>>>>,
    /// Original timestamps of messages that have been edited, persisted to
    /// edited_messages.json. Used to show an "edited" indicator that survives
    /// restarts (the presage store keeps no edit marker of its own).
    edited_messages: Arc<RwLock<HashSet<u64>>>,
    /// ringrtc call manager (lazy-initialized on first call)
    call_manager: std::sync::OnceLock<Arc<tokio::sync::Mutex<HushCallManager>>>,
    /// Call event listener for forwarding ringrtc events to Swift
    call_listener: Arc<RwLock<Option<Arc<dyn CallEventListener>>>>,
    /// Disappearing-messages timers and pending deletions
    expiry: Arc<Expiry>,
}

#[uniffi::export]
impl SignalClient {
    /// Create a new Signal client with the given data directory
    #[uniffi::constructor]
    pub fn new(data_dir: String) -> Result<Arc<Self>, SignalError> {
        // Initialize logging
        crate::init_logging();
        eprintln!("[RUST] Creating SignalClient with data_dir: {}", data_dir);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(8 * 1024 * 1024)
            .build()
            .map_err(|e| SignalError::InternalError {
                message: format!("Failed to create runtime: {}", e),
            })?;

        let store_path = PathBuf::from(&data_dir).join("signal.db");

        // Ensure parent directory exists
        if let Some(parent) = store_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| SignalError::StorageError {
                message: format!("Failed to create data directory: {}", e),
            })?;
        }

        // Try to load existing manager
        let local = tokio::task::LocalSet::new();
        let (manager, user_id) = local.block_on(&runtime, async {
            // SqliteStore expects a sqlite:// URL or plain path
            let db_url = format!("sqlite://{}?mode=rwc", store_path.display());
            info!("Opening database at: {}", db_url);

            let store = SqliteStore::open(&db_url, OnNewIdentity::Trust)
                .await
                .map_err(|e| SignalError::StorageError {
                    message: e.to_string(),
                })?;

            match presage::Manager::load_registered(store).await {
                Ok(mgr) => {
                    let user_id = mgr.registration_data().service_ids.aci;
                    info!("Loaded existing registration for user {}", user_id);
                    Ok((Some(mgr), Some(user_id)))
                }
                Err(presage::Error::NotYetRegisteredError) => {
                    info!("No existing registration found");
                    Ok((None, None))
                }
                Err(e) => Err(SignalError::from(e)),
            }
        })?;

        let data_dir = PathBuf::from(&data_dir);

        // Load persisted read state
        let read_state = load_read_state(&data_dir);
        let read_receipts = load_read_receipts(&data_dir);
        let edited_messages = load_edited_messages(&data_dir);
        let expiry = Arc::new(Expiry::load(&data_dir));

        Ok(Arc::new(Self {
            manager: RwLock::new(manager),
            store_path,
            data_dir,
            runtime,
            stop_flag: Arc::new(AtomicBool::new(false)),
            user_id: RwLock::new(user_id),
            is_receiving: Arc::new(AtomicBool::new(false)),
            read_state: Arc::new(RwLock::new(read_state)),
            listener: Arc::new(RwLock::new(None)),
            inflight_downloads: Arc::new(RwLock::new(HashSet::new())),
            read_receipts: Arc::new(RwLock::new(read_receipts)),
            edited_messages: Arc::new(RwLock::new(edited_messages)),
            call_manager: std::sync::OnceLock::new(),
            call_listener: Arc::new(RwLock::new(None)),
            expiry,
        }))
    }

    /// Check if the client is linked to a Signal account
    pub fn is_linked(&self) -> bool {
        self.manager.read().is_some()
    }

    /// Get the current user's UUID (if linked)
    pub fn get_user_id(&self) -> Option<String> {
        self.user_id.read().map(|id| id.to_string())
    }

    /// Start the device linking process with callbacks
    /// This function blocks until linking is complete
    /// The callback's on_qr_code_url will be called with the QR URL to display
    pub fn start_linking(
        &self,
        device_name: String,
        callback: Box<dyn LinkingCallback>,
    ) -> Result<(), SignalError> {
        eprintln!("[RUST] start_linking called with device_name: {}", device_name);

        if self.is_linked() {
            eprintln!("[RUST] Already linked, returning error");
            return Err(SignalError::AlreadyLinked);
        }

        eprintln!("[RUST] About to call runtime.block_on");

        // Use stacker for dynamic stack growth - crypto operations during linking are stack-hungry
        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                eprintln!("[RUST] Inside block_on async block");
            // SqliteStore expects a sqlite:// URL or plain path
            let db_url = format!("sqlite://{}?mode=rwc", self.store_path.display());
            eprintln!("[RUST] Opening store at: {}", db_url);

            let store = SqliteStore::open(&db_url, OnNewIdentity::Trust)
                .await
                .map_err(|e| {
                    eprintln!("[RUST] Failed to open store: {}", e);
                    SignalError::StorageError {
                        message: e.to_string(),
                    }
                })?;

            eprintln!("[RUST] Store opened successfully, starting link_secondary_device");

            let (tx, rx) = oneshot::channel();

            // Create the linking future
            let link_task = async {
                eprintln!("[RUST] Calling presage::Manager::link_secondary_device...");
                let result = presage::Manager::link_secondary_device(
                    store,
                    SignalServers::Production,
                    device_name,
                    tx,
                )
                .await;

                match &result {
                    Ok(_) => eprintln!("[RUST] link_secondary_device completed successfully"),
                    Err(e) => eprintln!("[RUST] link_secondary_device failed: {:?}", e),
                }

                result.map_err(SignalError::from)
            };

            // Task to receive QR URL and call the callback
            let callback_ref = &callback;
            let qr_callback_task = async move {
                eprintln!("[RUST] Waiting for QR code URL from channel...");
                match rx.await {
                    Ok(qr_url) => {
                        let url_string = qr_url.to_string();
                        eprintln!("[RUST] Got QR code URL: {}", url_string);
                        callback_ref.on_qr_code_url(url_string);
                        Ok::<_, SignalError>(())
                    }
                    Err(e) => {
                        eprintln!("[RUST] Failed to receive QR code URL from channel: {:?}", e);
                        Err(SignalError::LinkingFailed {
                            message: "Failed to receive QR code URL".to_string(),
                        })
                    }
                }
            };

            // Run both linking and QR callback concurrently
            eprintln!("[RUST] Running link_task and qr_callback_task concurrently...");
            let result = tokio::try_join!(link_task, qr_callback_task);

            match result {
                Ok((manager, _)) => {
                    let new_user_id = manager.registration_data().service_ids.aci;
                    eprintln!("[RUST] Linking completed for user {}", new_user_id);

                    // Store the manager
                    *self.manager.write() = Some(manager);
                    *self.user_id.write() = Some(new_user_id);

                    callback.on_linking_complete();
                    Ok(())
                }
                Err(e) => {
                    eprintln!("[RUST] Linking failed with error: {}", e);
                    callback.on_linking_error(e.to_string());
                    Err(e)
                }
            }
        })
        })
    }

    /// Get the list of all channels (contacts and groups)
    pub fn get_channels(&self) -> Result<Vec<Channel>, SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;
        let avatars_dir = self.data_dir.join("avatars");
        let _ = std::fs::create_dir_all(&avatars_dir);

        let local = tokio::task::LocalSet::new();
        local.block_on(&self.runtime, async {
            let mut channels = Vec::new();

            // Query threads table directly via rusqlite to discover ALL conversations,
            // not just those with synced contacts/groups.
            let conn = rusqlite::Connection::open_with_flags(
                &self.store_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| SignalError::StorageError {
                message: format!("Failed to open DB for thread scan: {}", e),
            })?;

            let mut stmt = conn
                .prepare("SELECT id, group_master_key, recipient_id FROM threads")
                .map_err(|e| SignalError::StorageError {
                    message: format!("Failed to query threads: {}", e),
                })?;

            struct ThreadRow {
                group_master_key: Option<Vec<u8>>,
                recipient_id: Option<Vec<u8>>,
            }

            let thread_rows: Vec<ThreadRow> = stmt
                .query_map([], |row| {
                    Ok(ThreadRow {
                        group_master_key: row.get(1)?,
                        recipient_id: row.get(2)?,
                    })
                })
                .map_err(|e| SignalError::StorageError {
                    message: format!("Failed to iterate threads: {}", e),
                })?
                .filter_map(|r| r.ok())
                .collect();

            // Done with rusqlite — drop connection before entering presage store calls
            drop(stmt);
            drop(conn);

            for thread_row in &thread_rows {
                if let Some(master_key_bytes) = &thread_row.group_master_key {
                    // Group thread
                    if master_key_bytes.len() != 32 {
                        continue;
                    }
                    let key: [u8; 32] = master_key_bytes.as_slice().try_into().unwrap();
                    let group_id = hex::encode(&key);

                    let name = match manager.store().group(key).await {
                        Ok(Some(g)) => g.title,
                        _ => group_id.clone(),
                    };

                    let avatar_file = avatars_dir.join(&group_id);
                    let mut avatar_path = if avatar_file.exists() {
                        Some(avatar_file.to_string_lossy().to_string())
                    } else {
                        None
                    };

                    if avatar_path.is_none() {
                        if let Ok(Some(avatar_bytes)) =
                            manager.store().group_avatar(key).await
                        {
                            if !avatar_bytes.is_empty() {
                                if std::fs::write(&avatar_file, &avatar_bytes).is_ok() {
                                    avatar_path =
                                        Some(avatar_file.to_string_lossy().to_string());
                                }
                            }
                        }
                    }

                    channels.push(Channel {
                        id: group_id,
                        name,
                        is_group: true,
                        unread_count: 0,
                        last_message: None,
                        last_message_timestamp: None,
                        avatar_path,
                        phone_number: None,
                        expire_timer: 0,
                    });
                } else if let Some(recipient_id_bytes) = &thread_row.recipient_id {
                    // Contact thread — recipient_id is stored as a 16-byte UUID blob
                    let uuid = match Uuid::from_slice(recipient_id_bytes) {
                        Ok(u) => u,
                        Err(_) => continue,
                    };
                    let channel_id = uuid.to_string();
                    let service_id = ServiceId::from(Aci::from(uuid));

                    let (name, phone_number) =
                        resolve_contact_name(manager, uuid, &service_id).await;

                    let avatar_file = avatars_dir.join(&channel_id);
                    let mut avatar_path = if avatar_file.exists() {
                        Some(avatar_file.to_string_lossy().to_string())
                    } else {
                        None
                    };

                    // If not on disk, try reading from the store cache
                    if avatar_path.is_none() {
                        let profile_key = manager
                            .store()
                            .profile_key(&service_id)
                            .await
                            .ok()
                            .flatten();

                        if let Some(profile_key) = profile_key {
                            if let Ok(Some(avatar_bytes)) =
                                manager.store().profile_avatar(uuid, profile_key).await
                            {
                                if !avatar_bytes.is_empty() {
                                    if std::fs::write(&avatar_file, &avatar_bytes).is_ok() {
                                        avatar_path =
                                            Some(avatar_file.to_string_lossy().to_string());
                                    }
                                }
                            }
                        }
                    }

                    channels.push(Channel {
                        id: channel_id,
                        name,
                        is_group: false,
                        unread_count: 0,
                        last_message: None,
                        last_message_timestamp: None,
                        avatar_path,
                        phone_number,
                        expire_timer: 0,
                    });
                }
            }

            // Read the persisted read-state so we can compute unread counts
            let read_state = self.read_state.read().clone();
            let my_user_id = self.user_id.read();
            let now = expiry::now_ms();

            // Populate last message timestamps and unread counts from stored messages
            for channel in &mut channels {
                let thread = if channel.is_group {
                    let key_bytes = match hex::decode(&channel.id) {
                        Ok(b) if b.len() == 32 => b,
                        _ => continue,
                    };
                    let key: [u8; 32] = key_bytes.try_into().unwrap();
                    Thread::Group(key)
                } else {
                    match channel.id.parse::<Uuid>() {
                        Ok(uuid) => Thread::Contact(ServiceId::from(Aci::from(uuid))),
                        Err(_) => continue,
                    }
                };

                let last_read_ts = read_state.get(&channel.id).copied().unwrap_or(0);
                channel.expire_timer = channel_timer(manager, &self.expiry, &channel.id).await;

                // messages() returns results ordered by ts DESC, so first = most recent
                if let Ok(messages_iter) = manager.store().messages(&thread, ..).await {
                    let mut got_last = false;
                    let mut unread = 0u32;
                    // Cap iteration to avoid scanning thousands of messages for
                    // channels that have never been read (last_read_ts == 0)
                    const MAX_SCAN: u32 = 500;
                    let mut scanned = 0u32;
                    for result in messages_iter {
                        if let Ok(content) = result {
                            let ts = content.metadata.timestamp;
                            let sender_uuid = content.metadata.sender.raw_uuid();
                            let is_outgoing = my_user_id.map_or(false, |me| sender_uuid == me);

                            // Skip protocol-level messages (profile key updates, etc.)
                            // and reaction messages (they aren't visible as standalone messages)
                            let should_skip = match &content.body {
                                ContentBody::DataMessage(dm) => {
                                    if dm.reaction.is_some() {
                                        true
                                    } else {
                                        let flags = dm.flags.unwrap_or(0);
                                        flags != 0 && dm.body.is_none() && dm.attachments.is_empty()
                                    }
                                }
                                ContentBody::SynchronizeMessage(sync) => {
                                    if let Some(sent) = &sync.sent {
                                        if let Some(dm) = &sent.message {
                                            if dm.reaction.is_some() {
                                                true
                                            } else {
                                                let flags = dm.flags.unwrap_or(0);
                                                flags != 0 && dm.body.is_none() && dm.attachments.is_empty()
                                            }
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    }
                                }
                                _ => false,
                            };
                            if should_skip {
                                continue;
                            }

                            // Already past its disappearing timer; the expiry
                            // task just hasn't deleted it yet
                            let timer = expiry::disappearing_timer_of(&content.body);
                            if expiry::expires_at(&self.expiry, &channel.id, ts, timer, is_outgoing, last_read_ts)
                                .is_some_and(|due| due <= now)
                            {
                                continue;
                            }

                            scanned += 1;

                            if !got_last {
                                channel.last_message_timestamp = Some(ts);
                                let (body, attachments, body_ranges) = match &content.body {
                                    ContentBody::DataMessage(dm) => {
                                        (dm.body.clone(), &dm.attachments, &dm.body_ranges)
                                    }
                                    ContentBody::SynchronizeMessage(sync) => {
                                        if let Some(sent) = &sync.sent {
                                            if let Some(dm) = &sent.message {
                                                (dm.body.clone(), &dm.attachments, &dm.body_ranges)
                                            } else {
                                                (None, &vec![] as &Vec<AttachmentPointer>, &vec![] as &Vec<presage::proto::BodyRange>)
                                            }
                                        } else {
                                            (None, &vec![] as &Vec<AttachmentPointer>, &vec![] as &Vec<presage::proto::BodyRange>)
                                        }
                                    }
                                    ContentBody::CallMessage(call) => {
                                        if call.offer.is_some() {
                                            let is_video = call.offer.as_ref()
                                                .and_then(|o| o.r#type)
                                                .map(|t| t == call_message::offer::Type::OfferVideoCall as i32)
                                                .unwrap_or(false);
                                            let label = if is_outgoing {
                                                if is_video { "Video call" } else { "Voice call" }
                                            } else if is_video {
                                                "Missed video call"
                                            } else {
                                                "Missed voice call"
                                            };
                                            (Some(label.to_string()), &vec![] as &Vec<AttachmentPointer>, &vec![] as &Vec<presage::proto::BodyRange>)
                                        } else {
                                            continue;
                                        }
                                    }
                                    _ => (None, &vec![] as &Vec<AttachmentPointer>, &vec![] as &Vec<presage::proto::BodyRange>),
                                };
                                let mut last_msg = body.or_else(|| {
                                    attachment_preview_text(attachments)
                                });
                                // Replace U+FFFC mention placeholders in preview text
                                if let Some(ref text) = last_msg {
                                    let raw = extract_mentions(body_ranges);
                                    if !raw.is_empty() {
                                        let mut resolved = resolve_mentions(&raw, manager).await;
                                        last_msg = Some(replace_mention_placeholders(text, &mut resolved));
                                    }
                                }
                                channel.last_message = last_msg;
                                got_last = true;
                            }

                            // Count incoming messages newer than last_read_ts
                            if !is_outgoing && ts > last_read_ts {
                                unread += 1;
                            }

                            // Once we're past the last-read boundary, no more unreads
                            if ts <= last_read_ts {
                                break;
                            }

                            // Cap to avoid scanning entire history for never-read channels
                            if scanned >= MAX_SCAN {
                                break;
                            }
                        }
                    }
                    channel.unread_count = unread;
                }
            }

            // Sort by most recent message first
            channels.sort_by(|a, b| b.last_message_timestamp.cmp(&a.last_message_timestamp));

            Ok(channels)
        })
    }

    /// Get messages for a specific channel
    pub fn get_messages(
        &self,
        channel_id: String,
        limit: u32,
    ) -> Result<Vec<Message>, SignalError> {
        let manager_guard = self.manager.read();
        let manager = manager_guard.as_ref().ok_or(SignalError::NotLinked)?;
        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;
        let attachments_dir = self.data_dir.join("attachments");
        let _ = std::fs::create_dir_all(&attachments_dir);
        let listener = self.listener.read().clone();
        let inflight = self.inflight_downloads.clone();
        let runtime_handle = self.runtime.handle().clone();

        let local = tokio::task::LocalSet::new();
        local.block_on(&self.runtime, async {
            let thread = if channel_id.len() == 64 {
                // Hex-encoded group master key
                let key_bytes = hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                    message: "Invalid group ID".to_string(),
                })?;
                let key: [u8; 32] = key_bytes.try_into().map_err(|_| SignalError::ParseError {
                    message: "Invalid group key length".to_string(),
                })?;
                Thread::Group(key)
            } else {
                let uuid: Uuid = channel_id.parse().map_err(|_| SignalError::ParseError {
                    message: "Invalid UUID".to_string(),
                })?;
                Thread::Contact(ServiceId::from(Aci::from(uuid)))
            };

            let mut messages_with_pointers = Vec::new();
            let mut reaction_events = Vec::new();
            // Track call offer id → message index, and answered call ids
            let mut call_offer_indices: HashMap<u64, usize> = HashMap::new();
            let mut answered_call_ids: HashSet<u64> = HashSet::new();

            let last_read_ts = self.read_state.read().get(&channel_id).copied().unwrap_or(0);
            let now = expiry::now_ms();

            if let Ok(iter) = manager.store().messages(&thread, ..).await {
                // Messages come DESC (newest first); take `limit` newest
                let limit = limit as usize;
                for result in iter {
                    if let Ok(content) = result {
                        // Leave out messages whose disappearing timer has run out
                        let expires_at = expiry::expires_at(
                            &self.expiry,
                            &channel_id,
                            content.metadata.timestamp,
                            expiry::disappearing_timer_of(&content.body),
                            content.metadata.sender.raw_uuid() == my_user_id,
                            last_read_ts,
                        );
                        if expires_at.is_some_and(|due| due <= now) {
                            continue;
                        }
                        // Extract call offer id before process_content consumes it
                        let call_offer_id = match &content.body {
                            ContentBody::CallMessage(call) => call.offer.as_ref().and_then(|o| o.id),
                            _ => None,
                        };
                        match process_content(&content, my_user_id, Some(&channel_id)) {
                            Some(ProcessedContent::Message(msg, pointers, raw_mentions, raw_previews, raw_quote)) => {
                                let idx = messages_with_pointers.len();
                                if let Some(cid) = call_offer_id {
                                    call_offer_indices.insert(cid, idx);
                                }
                                messages_with_pointers.push((msg, pointers, raw_mentions, raw_previews, raw_quote));
                                if limit > 0 && messages_with_pointers.len() >= limit {
                                    break;
                                }
                            }
                            // A raw edit blob in the store is unusual (presage normally
                            // unwraps edits into plain DataMessages), but handle it
                            // defensively: treat the new content as a normal message
                            // keyed under the original timestamp.
                            Some(ProcessedContent::Edit(msg, pointers, raw_mentions, raw_previews, raw_quote, _)) => {
                                messages_with_pointers.push((msg, pointers, raw_mentions, raw_previews, raw_quote));
                                if limit > 0 && messages_with_pointers.len() >= limit {
                                    break;
                                }
                            }
                            Some(ProcessedContent::Reaction(reaction)) => {
                                reaction_events.push(reaction);
                            }
                            Some(ProcessedContent::CallAnswer { call_id }) => {
                                answered_call_ids.insert(call_id);
                            }
                            Some(ProcessedContent::ReadReceipt { .. }) => {}
                            Some(ProcessedContent::ReadSync { .. }) => {}
                            Some(ProcessedContent::Typing { .. }) => {}
                            None => {}
                        }
                    }
                }
            }

            // Upgrade missed calls to answered if we saw a corresponding Answer
            for (call_id, idx) in &call_offer_indices {
                if answered_call_ids.contains(call_id) {
                    let msg = &mut messages_with_pointers[*idx].0;
                    match msg.message_type {
                        MessageType::MissedAudioCall => msg.message_type = MessageType::AudioCall,
                        MessageType::MissedVideoCall => msg.message_type = MessageType::VideoCall,
                        _ => {}
                    }
                }
            }

            // Check attachment cache (no network) and spawn background downloads for uncached
            let is_group = channel_id.len() == 64;
            let mut sender_name_cache: HashMap<String, Option<String>> = HashMap::new();
            let mut messages = Vec::new();
            for (mut msg, pointers, raw_mentions, raw_previews, raw_quote) in messages_with_pointers {
                if !pointers.is_empty() {
                    for (idx, pointer) in pointers.iter().enumerate() {
                        let (attachment, cache_key) =
                            check_attachment_cache(pointer, &attachments_dir);

                        // If not cached and we have a listener, spawn background download
                        if attachment.file_path.is_none() {
                            if let Some(ref listener) = listener {
                                spawn_background_download(
                                    &runtime_handle,
                                    manager.clone(),
                                    pointer.clone(),
                                    attachments_dir.clone(),
                                    channel_id.clone(),
                                    msg.id.clone(),
                                    idx as u32,
                                    listener.clone(),
                                    inflight.clone(),
                                    cache_key,
                                );
                            }
                        }
                        msg.attachments.push(attachment);
                    }
                }
                // Process link preview images
                for (idx, (mut preview, image_pointer)) in raw_previews.into_iter().enumerate() {
                    if let Some(pointer) = image_pointer {
                        let (attachment, cache_key) =
                            check_attachment_cache(&pointer, &attachments_dir);
                        if attachment.file_path.is_some() {
                            preview.image = Some(attachment);
                        } else if let Some(ref listener) = listener {
                            spawn_preview_image_download(
                                &runtime_handle,
                                manager.clone(),
                                pointer,
                                attachments_dir.clone(),
                                channel_id.clone(),
                                msg.id.clone(),
                                idx as u32,
                                listener.clone(),
                                inflight.clone(),
                                cache_key,
                            );
                        }
                    }
                    msg.previews.push(preview);
                }
                // Resolve sender name for incoming group messages
                if is_group && !msg.is_outgoing {
                    let sid = &msg.sender_id;
                    if !sender_name_cache.contains_key(sid) {
                        let name = if let Ok(uuid) = sid.parse::<Uuid>() {
                            let service_id = ServiceId::from(Aci::from(uuid));
                            let (n, _) = resolve_contact_name_readonly(manager, uuid, &service_id).await;
                            if n.is_empty() { None } else { Some(n) }
                        } else {
                            None
                        };
                        sender_name_cache.insert(sid.clone(), name);
                    }
                    msg.sender_name = sender_name_cache.get(sid).cloned().flatten();
                }
                // Resolve mentions and replace U+FFFC placeholders in body
                if !raw_mentions.is_empty() {
                    let (body, mentions) =
                        resolve_body(msg.body.as_deref(), &raw_mentions, manager).await;
                    msg.body = body;
                    msg.mentions = mentions;
                }
                // Resolve quote author name
                if let Some((quote_id, ref author_aci, ref quote_text, ref quote_mentions)) = raw_quote {
                    let author_name = if let Ok(uuid) = author_aci.parse::<Uuid>() {
                        if uuid == my_user_id {
                            Some("You".to_string())
                        } else if let Some(cached) = sender_name_cache.get(&uuid.to_string()) {
                            cached.clone()
                        } else {
                            let sid = ServiceId::from(Aci::from(uuid));
                            let (n, _) = resolve_contact_name_readonly(manager, uuid, &sid).await;
                            if n.is_empty() { None } else { Some(n) }
                        }
                    } else {
                        None
                    };
                    let (quote_text, quote_mentions) =
                        resolve_body(quote_text.as_deref(), quote_mentions, manager).await;
                    msg.quote = Some(Quote {
                        id: quote_id,
                        author_id: author_aci.clone(),
                        author_name,
                        text: quote_text,
                        mentions: quote_mentions,
                    });
                }
                messages.push(msg);
            }

            // Aggregate reactions onto their target messages.
            let mut reaction_map: HashMap<u64, HashMap<String, String>> = HashMap::new();
            for evt in &reaction_events {
                let entry = reaction_map
                    .entry(evt.target_timestamp)
                    .or_default();
                if evt.remove {
                    entry.remove(&evt.sender_id);
                } else {
                    entry.insert(evt.sender_id.clone(), evt.emoji.clone());
                }
            }

            // Attach reactions to their target messages
            for msg in &mut messages {
                if let Some(sender_emoji_map) = reaction_map.remove(&msg.timestamp) {
                    for (sender_id, emoji) in sender_emoji_map {
                        msg.reactions.push(Reaction {
                            emoji,
                            sender_id,
                            target_timestamp: msg.timestamp,
                        });
                    }
                }
            }

            // Apply persisted read receipt data to outgoing messages
            let read_receipts = self.read_receipts.read();
            for msg in &mut messages {
                if msg.is_outgoing {
                    if let Some(readers) = read_receipts.get(&msg.timestamp) {
                        msg.read_by = readers.clone();
                        if !readers.is_empty() {
                            msg.status = MessageStatus::Read;
                        }
                    }
                }
            }

            // Flag messages that have been edited (persisted across restarts)
            let edited = self.edited_messages.read();
            if !edited.is_empty() {
                for msg in &mut messages {
                    if edited.contains(&msg.timestamp) {
                        msg.edited = true;
                    }
                }
            }
            drop(edited);

            // messages() returns DESC order; reverse to chronological
            messages.reverse();
            Ok(messages)
        })
    }

    /// Send a text message to a channel
    pub fn send_message(
        &self,
        channel_id: String,
        text: String,
        mentions: Vec<Mention>,
    ) -> Result<Message, SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;

        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;

        // Use stacker for dynamic stack growth - encryption operations are stack-hungry
        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        // Log device_id for sync debugging
        tracing::info!(
            "HUSH_SYNC_DEBUG: device_id={:?}, my_user_id={}, channel_id={}",
            manager.device_id(),
            my_user_id,
            channel_id
        );

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;

            let (body, body_ranges) = encode_mentions(&text, &mentions);
            let mut data_message = DataMessage {
                body: Some(body),
                timestamp: Some(timestamp),
                required_protocol_version: mentions_protocol_version(&body_ranges),
                body_ranges,
                ..Default::default()
            };
            let expire_timer =
                apply_outgoing_timer(manager, &self.expiry, &channel_id, &mut data_message).await;

            // Check if this is a group or direct message
            if channel_id.len() == 64 {
                // Hex-encoded master key bytes (32 bytes = 64 hex chars) -> group
                let master_key_bytes = hex::decode(&channel_id).map_err(|_| {
                    SignalError::ParseError {
                        message: "Invalid group ID".to_string(),
                    }
                })?;

                // For groups, we need to include group context
                let mut data_message = data_message;
                data_message.group_v2 = Some(GroupContextV2 {
                    master_key: Some(master_key_bytes.clone()),
                    revision: Some(0),
                    ..Default::default()
                });

                // presage's send_message_to_group handles sync messages internally
                tracing::info!("HUSH_SYNC: sending group message (presage handles sync internally)");
                manager
                    .send_message_to_group(&master_key_bytes, data_message.clone(), timestamp)
                    .await
                    .map_err(|e| {
                        tracing::error!("HUSH_SYNC: group send failed: {}", e);
                        SignalError::SendFailed {
                            message: e.to_string(),
                        }
                    })?;
                tracing::info!("HUSH_SYNC: group message sent successfully (sync should have been sent by presage)");
            } else {
                // UUID -> direct message
                let recipient_uuid: Uuid =
                    channel_id.parse().map_err(|_| SignalError::ParseError {
                        message: "Invalid UUID".to_string(),
                    })?;

                let recipient_aci = Aci::from(recipient_uuid);
                // presage's send_message handles sync messages internally
                tracing::info!("HUSH_SYNC: sending direct message to {:?} (presage handles sync internally)", recipient_aci);
                let body = ContentBody::DataMessage(data_message.clone());
                manager
                    .send_message(recipient_aci, body, timestamp)
                    .await
                    .map_err(|e| {
                        tracing::error!("HUSH_SYNC: direct send failed: {}", e);
                        SignalError::SendFailed {
                            message: e.to_string(),
                        }
                    })?;
                tracing::info!("HUSH_SYNC: direct message sent successfully (sync should have been sent by presage)");
            }

            self.track_sent(&channel_id, timestamp, expire_timer);
            Ok(Message {
                id: timestamp.to_string(),
                channel_id,
                sender_id: my_user_id.to_string(),
                sender_name: None,
                body: Some(text),
                timestamp,
                is_outgoing: true,
                status: MessageStatus::Sent,
                attachments: vec![],
                reactions: vec![],
                mentions,
                read_by: vec![],
                previews: vec![],
                quote: None,
                message_type: MessageType::Regular,
                edited: false,
                expire_timer,
            })
        })
        })
    }

    /// Send a message with file attachments to a channel
    pub fn send_message_with_attachments(
        &self,
        channel_id: String,
        text: Option<String>,
        attachment_paths: Vec<String>,
        mentions: Vec<Mention>,
    ) -> Result<Message, SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;

        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;

                // Read files and build attachment specs
                let mut specs: Vec<(AttachmentSpec, Vec<u8>)> = Vec::new();
                let mut file_names: Vec<Option<String>> = Vec::new();
                let mut content_types: Vec<String> = Vec::new();

                for path_str in &attachment_paths {
                    let path = std::path::Path::new(path_str);
                    let data = std::fs::read(path).map_err(|e| SignalError::InternalError {
                        message: format!("Failed to read file {}: {}", path_str, e),
                    })?;

                    let mime = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();
                    let file_name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string());

                    let spec = AttachmentSpec {
                        content_type: mime.clone(),
                        length: data.len(),
                        file_name: file_name.clone(),
                        ..Default::default()
                    };

                    content_types.push(mime);
                    file_names.push(file_name);
                    specs.push((spec, data));
                }

                // Upload attachments
                let results = manager
                    .upload_attachments(specs)
                    .await
                    .map_err(|e| SignalError::SendFailed {
                        message: format!("Failed to upload attachments: {}", e),
                    })?;

                // Fail the whole send rather than silently dropping attachments
                // (and sending just the caption) when an upload fails.
                let mut pointers = Vec::new();
                for result in results {
                    match result {
                        Ok(pointer) => pointers.push(pointer),
                        Err(e) => {
                            warn!("Failed to upload attachment: {:?}", e);
                            return Err(SignalError::SendFailed {
                                message: format!("Attachment upload failed: {}", e),
                            });
                        }
                    }
                }

                // Build data message
                let (body, body_ranges) = encode_optional_mentions(text.as_deref(), &mentions);
                let mut data_message = DataMessage {
                    body,
                    timestamp: Some(timestamp),
                    required_protocol_version: mentions_protocol_version(&body_ranges),
                    body_ranges,
                    attachments: pointers,
                    ..Default::default()
                };
                let expire_timer =
                    apply_outgoing_timer(manager, &self.expiry, &channel_id, &mut data_message).await;

                // Send to group or direct
                if channel_id.len() == 64 {
                    let master_key_bytes =
                        hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                            message: "Invalid group ID".to_string(),
                        })?;

                    data_message.group_v2 = Some(GroupContextV2 {
                        master_key: Some(master_key_bytes.clone()),
                        revision: Some(0),
                        ..Default::default()
                    });

                    // presage handles sync messages internally
                    manager
                        .send_message_to_group(&master_key_bytes, data_message.clone(), timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                } else {
                    let recipient_uuid: Uuid =
                        channel_id.parse().map_err(|_| SignalError::ParseError {
                            message: "Invalid UUID".to_string(),
                        })?;

                    let recipient_aci = Aci::from(recipient_uuid);
                    // presage handles sync messages internally
                    let body = ContentBody::DataMessage(data_message.clone());
                    manager
                        .send_message(recipient_aci, body, timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                }

                // Build return attachments from original file paths
                let attachments: Vec<Attachment> = attachment_paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| Attachment {
                        content_type: content_types
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| "application/octet-stream".to_string()),
                        file_path: Some(path.clone()),
                        file_name: file_names.get(i).cloned().flatten(),
                        width: None,
                        height: None,
                        size: None,
                    })
                    .collect();

                self.track_sent(&channel_id, timestamp, expire_timer);
                Ok(Message {
                    id: timestamp.to_string(),
                    channel_id,
                    sender_id: my_user_id.to_string(),
                    sender_name: None,
                    body: text,
                    timestamp,
                    is_outgoing: true,
                    status: MessageStatus::Sent,
                    attachments,
                    reactions: vec![],
                    mentions,
                    read_by: vec![],
                    previews: vec![],
                    quote: None,
                    message_type: MessageType::Regular,
                    edited: false,
                    expire_timer,
                })
            })
        })
    }

    /// Send a message with link previews (and optional attachments) to a channel
    pub fn send_message_with_previews(
        &self,
        channel_id: String,
        text: Option<String>,
        attachment_paths: Vec<String>,
        link_previews: Vec<LinkPreviewData>,
        mentions: Vec<Mention>,
    ) -> Result<Message, SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;
        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;

                // Upload regular attachments
                let mut attachment_specs: Vec<(AttachmentSpec, Vec<u8>)> = Vec::new();
                let mut file_names: Vec<Option<String>> = Vec::new();
                let mut content_types: Vec<String> = Vec::new();

                for path_str in &attachment_paths {
                    let path = std::path::Path::new(path_str);
                    let data = std::fs::read(path).map_err(|e| SignalError::InternalError {
                        message: format!("Failed to read file {}: {}", path_str, e),
                    })?;
                    let mime = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();
                    let file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
                    let spec = AttachmentSpec {
                        content_type: mime.clone(),
                        length: data.len(),
                        file_name: file_name.clone(),
                        ..Default::default()
                    };
                    content_types.push(mime);
                    file_names.push(file_name);
                    attachment_specs.push((spec, data));
                }

                // Upload preview images
                let mut preview_image_specs: Vec<(usize, AttachmentSpec, Vec<u8>)> = Vec::new();
                for (i, lp) in link_previews.iter().enumerate() {
                    if let Some(ref image_path) = lp.image_path {
                        let path = std::path::Path::new(image_path);
                        if let Ok(data) = std::fs::read(path) {
                            let mime = mime_guess::from_path(path)
                                .first_or_octet_stream()
                                .to_string();
                            let file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
                            let spec = AttachmentSpec {
                                content_type: mime,
                                length: data.len(),
                                file_name,
                                ..Default::default()
                            };
                            preview_image_specs.push((i, spec, data));
                        }
                    }
                }

                // Combine all uploads into one batch
                let mut all_specs: Vec<(AttachmentSpec, Vec<u8>)> = Vec::new();
                let attachment_count = attachment_specs.len();
                all_specs.extend(attachment_specs);
                // Save preview index mapping before draining
                let preview_index_map: Vec<usize> = preview_image_specs.iter().map(|(i, _, _)| *i).collect();
                for (_, spec, data) in preview_image_specs {
                    all_specs.push((spec, data));
                }

                let mut attachment_pointers = Vec::new();
                let mut preview_image_pointers: HashMap<usize, AttachmentPointer> = HashMap::new();

                if !all_specs.is_empty() {
                    let results = manager
                        .upload_attachments(all_specs)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: format!("Failed to upload attachments: {}", e),
                        })?;

                    for (result_idx, result) in results.into_iter().enumerate() {
                        match result {
                            Ok(pointer) => {
                                if result_idx < attachment_count {
                                    attachment_pointers.push(pointer);
                                } else {
                                    let preview_spec_idx = result_idx - attachment_count;
                                    let preview_idx = preview_index_map[preview_spec_idx];
                                    preview_image_pointers.insert(preview_idx, pointer);
                                }
                            }
                            Err(e) => {
                                warn!("Failed to upload attachment: {:?}", e);
                                // Link preview images are best-effort; user
                                // attachments are not.
                                if result_idx < attachment_count {
                                    return Err(SignalError::SendFailed {
                                        message: format!("Attachment upload failed: {}", e),
                                    });
                                }
                            }
                        }
                    }
                }

                if attachment_pointers.is_empty() && text.is_none() && attachment_paths.is_empty() && link_previews.is_empty() {
                    return Err(SignalError::SendFailed {
                        message: "Nothing to send".to_string(),
                    });
                }

                // Build Preview proto objects
                let proto_previews: Vec<Preview> = link_previews
                    .iter()
                    .enumerate()
                    .map(|(i, lp)| {
                        Preview {
                            url: Some(lp.url.clone()),
                            title: lp.title.clone(),
                            description: lp.description.clone(),
                            image: preview_image_pointers.get(&i).cloned(),
                            date: lp.date,
                        }
                    })
                    .collect();

                // Build data message
                let (body, body_ranges) = encode_optional_mentions(text.as_deref(), &mentions);
                let mut data_message = DataMessage {
                    body,
                    timestamp: Some(timestamp),
                    required_protocol_version: mentions_protocol_version(&body_ranges),
                    body_ranges,
                    attachments: attachment_pointers,
                    preview: proto_previews,
                    ..Default::default()
                };
                let expire_timer =
                    apply_outgoing_timer(manager, &self.expiry, &channel_id, &mut data_message).await;

                // Send to group or direct
                if channel_id.len() == 64 {
                    let master_key_bytes =
                        hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                            message: "Invalid group ID".to_string(),
                        })?;
                    data_message.group_v2 = Some(GroupContextV2 {
                        master_key: Some(master_key_bytes.clone()),
                        revision: Some(0),
                        ..Default::default()
                    });
                    manager
                        .send_message_to_group(&master_key_bytes, data_message.clone(), timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                } else {
                    let recipient_uuid: Uuid =
                        channel_id.parse().map_err(|_| SignalError::ParseError {
                            message: "Invalid UUID".to_string(),
                        })?;
                    let recipient_aci = Aci::from(recipient_uuid);
                    let body = ContentBody::DataMessage(data_message.clone());
                    manager
                        .send_message(recipient_aci, body, timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                }

                // Build return attachments
                let attachments: Vec<Attachment> = attachment_paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| Attachment {
                        content_type: content_types
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| "application/octet-stream".to_string()),
                        file_path: Some(path.clone()),
                        file_name: file_names.get(i).cloned().flatten(),
                        width: None,
                        height: None,
                        size: None,
                    })
                    .collect();

                // Build return previews
                let previews: Vec<LinkPreview> = link_previews
                    .iter()
                    .map(|lp| {
                        let image = lp.image_path.as_ref().map(|p| {
                            let mime = mime_guess::from_path(p)
                                .first_or_octet_stream()
                                .to_string();
                            Attachment {
                                content_type: mime,
                                file_path: Some(p.clone()),
                                file_name: None,
                                width: None,
                                height: None,
                                size: None,
                            }
                        });
                        LinkPreview {
                            url: lp.url.clone(),
                            title: lp.title.clone(),
                            description: lp.description.clone(),
                            image,
                            date: lp.date,
                        }
                    })
                    .collect();

                self.track_sent(&channel_id, timestamp, expire_timer);
                Ok(Message {
                    id: timestamp.to_string(),
                    channel_id,
                    sender_id: my_user_id.to_string(),
                    sender_name: None,
                    body: text,
                    timestamp,
                    is_outgoing: true,
                    status: MessageStatus::Sent,
                    attachments,
                    reactions: vec![],
                    mentions,
                    read_by: vec![],
                    previews,
                    quote: None,
                    message_type: MessageType::Regular,
                    edited: false,
                    expire_timer,
                })
            })
        })
    }

    /// Send a message with a quote (reply to a previous message)
    pub fn send_message_with_quote(
        &self,
        channel_id: String,
        text: Option<String>,
        attachment_paths: Vec<String>,
        link_previews: Vec<LinkPreviewData>,
        quote: Quote,
        mentions: Vec<Mention>,
    ) -> Result<Message, SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;
        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        let quote_for_return = quote.clone();

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;

                // Upload regular attachments
                let mut attachment_specs: Vec<(AttachmentSpec, Vec<u8>)> = Vec::new();
                let mut file_names: Vec<Option<String>> = Vec::new();
                let mut content_types: Vec<String> = Vec::new();

                for path_str in &attachment_paths {
                    let path = std::path::Path::new(path_str);
                    let data = std::fs::read(path).map_err(|e| SignalError::InternalError {
                        message: format!("Failed to read file {}: {}", path_str, e),
                    })?;
                    let mime = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();
                    let file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
                    let spec = AttachmentSpec {
                        content_type: mime.clone(),
                        length: data.len(),
                        file_name: file_name.clone(),
                        ..Default::default()
                    };
                    content_types.push(mime);
                    file_names.push(file_name);
                    attachment_specs.push((spec, data));
                }

                // Upload preview images
                let mut preview_image_specs: Vec<(usize, AttachmentSpec, Vec<u8>)> = Vec::new();
                for (i, lp) in link_previews.iter().enumerate() {
                    if let Some(ref image_path) = lp.image_path {
                        let path = std::path::Path::new(image_path);
                        if let Ok(data) = std::fs::read(path) {
                            let mime = mime_guess::from_path(path)
                                .first_or_octet_stream()
                                .to_string();
                            let file_name = path.file_name().map(|n| n.to_string_lossy().to_string());
                            let spec = AttachmentSpec {
                                content_type: mime,
                                length: data.len(),
                                file_name,
                                ..Default::default()
                            };
                            preview_image_specs.push((i, spec, data));
                        }
                    }
                }

                // Combine all uploads into one batch
                let mut all_specs: Vec<(AttachmentSpec, Vec<u8>)> = Vec::new();
                let attachment_count = attachment_specs.len();
                all_specs.extend(attachment_specs);
                let preview_index_map: Vec<usize> = preview_image_specs.iter().map(|(i, _, _)| *i).collect();
                for (_, spec, data) in preview_image_specs {
                    all_specs.push((spec, data));
                }

                let mut attachment_pointers = Vec::new();
                let mut preview_image_pointers: HashMap<usize, AttachmentPointer> = HashMap::new();

                if !all_specs.is_empty() {
                    let results = manager
                        .upload_attachments(all_specs)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: format!("Failed to upload attachments: {}", e),
                        })?;

                    for (result_idx, result) in results.into_iter().enumerate() {
                        match result {
                            Ok(pointer) => {
                                if result_idx < attachment_count {
                                    attachment_pointers.push(pointer);
                                } else {
                                    let preview_spec_idx = result_idx - attachment_count;
                                    let preview_idx = preview_index_map[preview_spec_idx];
                                    preview_image_pointers.insert(preview_idx, pointer);
                                }
                            }
                            Err(e) => {
                                warn!("Failed to upload attachment: {:?}", e);
                                // Link preview images are best-effort; user
                                // attachments are not.
                                if result_idx < attachment_count {
                                    return Err(SignalError::SendFailed {
                                        message: format!("Attachment upload failed: {}", e),
                                    });
                                }
                            }
                        }
                    }
                }

                // Build Preview proto objects
                let proto_previews: Vec<Preview> = link_previews
                    .iter()
                    .enumerate()
                    .map(|(i, lp)| {
                        Preview {
                            url: Some(lp.url.clone()),
                            title: lp.title.clone(),
                            description: lp.description.clone(),
                            image: preview_image_pointers.get(&i).cloned(),
                            date: lp.date,
                        }
                    })
                    .collect();

                // Build data message with quote
                let (body, body_ranges) = encode_optional_mentions(text.as_deref(), &mentions);
                let (quote_text, quote_ranges) =
                    encode_optional_mentions(quote.text.as_deref(), &quote.mentions);
                let mut data_message = DataMessage {
                    body,
                    timestamp: Some(timestamp),
                    required_protocol_version: mentions_protocol_version(&body_ranges)
                        .or(mentions_protocol_version(&quote_ranges)),
                    body_ranges,
                    attachments: attachment_pointers,
                    preview: proto_previews,
                    quote: Some(presage::proto::data_message::Quote {
                        id: Some(quote.id),
                        author_aci: Some(quote.author_id.clone()),
                        text: quote_text,
                        body_ranges: quote_ranges,
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let expire_timer =
                    apply_outgoing_timer(manager, &self.expiry, &channel_id, &mut data_message).await;

                // Send to group or direct
                if channel_id.len() == 64 {
                    let master_key_bytes =
                        hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                            message: "Invalid group ID".to_string(),
                        })?;
                    data_message.group_v2 = Some(GroupContextV2 {
                        master_key: Some(master_key_bytes.clone()),
                        revision: Some(0),
                        ..Default::default()
                    });
                    manager
                        .send_message_to_group(&master_key_bytes, data_message.clone(), timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                } else {
                    let recipient_uuid: Uuid =
                        channel_id.parse().map_err(|_| SignalError::ParseError {
                            message: "Invalid UUID".to_string(),
                        })?;
                    let recipient_aci = Aci::from(recipient_uuid);
                    let body = ContentBody::DataMessage(data_message.clone());
                    manager
                        .send_message(recipient_aci, body, timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                }

                // Build return attachments
                let attachments: Vec<Attachment> = attachment_paths
                    .iter()
                    .enumerate()
                    .map(|(i, path)| Attachment {
                        content_type: content_types
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| "application/octet-stream".to_string()),
                        file_path: Some(path.clone()),
                        file_name: file_names.get(i).cloned().flatten(),
                        width: None,
                        height: None,
                        size: None,
                    })
                    .collect();

                // Build return previews
                let previews: Vec<LinkPreview> = link_previews
                    .iter()
                    .map(|lp| {
                        let image = lp.image_path.as_ref().map(|p| {
                            let mime = mime_guess::from_path(p)
                                .first_or_octet_stream()
                                .to_string();
                            Attachment {
                                content_type: mime,
                                file_path: Some(p.clone()),
                                file_name: None,
                                width: None,
                                height: None,
                                size: None,
                            }
                        });
                        LinkPreview {
                            url: lp.url.clone(),
                            title: lp.title.clone(),
                            description: lp.description.clone(),
                            image,
                            date: lp.date,
                        }
                    })
                    .collect();

                self.track_sent(&channel_id, timestamp, expire_timer);
                Ok(Message {
                    id: timestamp.to_string(),
                    channel_id,
                    sender_id: my_user_id.to_string(),
                    sender_name: None,
                    body: text,
                    timestamp,
                    is_outgoing: true,
                    status: MessageStatus::Sent,
                    attachments,
                    reactions: vec![],
                    mentions,
                    read_by: vec![],
                    previews,
                    quote: Some(quote_for_return),
                    message_type: MessageType::Regular,
                    edited: false,
                    expire_timer,
                })
            })
        })
    }

    /// Members of a group, for the @-mention picker. Names come from the local
    /// store; with `fetch_missing`, profiles of members we have no name for are
    /// downloaded as well.
    pub fn get_group_members(
        &self,
        channel_id: String,
        fetch_missing: bool,
    ) -> Result<Vec<GroupMember>, SignalError> {
        let key: [u8; 32] = hex::decode(&channel_id)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| SignalError::ParseError {
                message: "Invalid group ID".to_string(),
            })?;
        // Work on a clone so slow profile downloads don't hold up sending
        let mut manager = self
            .manager
            .read()
            .as_ref()
            .cloned()
            .ok_or(SignalError::NotLinked)?;
        let my_user_id = *self.user_id.read();
        let avatars_dir = self.data_dir.join("avatars");

        stacker::maybe_grow(512 * 1024, 8 * 1024 * 1024, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let group = manager
                    .store()
                    .group(key)
                    .await
                    .map_err(|e| SignalError::StorageError {
                        message: format!("Failed to load group: {}", e),
                    })?;
                let mut members = Vec::new();
                for member in group.map(|g| g.members).unwrap_or_default() {
                    let uuid = Uuid::from(member.aci);
                    let sid = ServiceId::from(member.aci);
                    let (mut name, phone_number) =
                        resolve_contact_name_readonly(&manager, uuid, &sid).await;
                    if name.is_empty() {
                        name = stored_profile_name(&manager, uuid, member.profile_key).await;
                    }
                    if name.is_empty() && fetch_missing {
                        match manager.retrieve_profile_by_uuid(uuid, member.profile_key).await {
                            Ok(profile) => {
                                name = profile.name.map(|n| n.to_string()).unwrap_or_default()
                            }
                            Err(e) => warn!("Failed to fetch profile of member {}: {}", uuid, e),
                        }
                    }
                    let avatar_file = avatars_dir.join(uuid.to_string());
                    members.push(GroupMember {
                        uuid: uuid.to_string(),
                        name,
                        phone_number,
                        avatar_path: avatar_file
                            .exists()
                            .then(|| avatar_file.to_string_lossy().to_string()),
                        is_self: my_user_id == Some(uuid),
                    });
                }
                Ok(members)
            })
        })
    }

    /// Fetch profile avatars for all contacts and group avatars from the network.
    /// Writes avatar images to disk so that get_channels() can return their paths.
    pub fn fetch_all_avatars(&self) -> Result<(), SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;
        let avatars_dir = self.data_dir.join("avatars");
        let _ = std::fs::create_dir_all(&avatars_dir);

        let local = tokio::task::LocalSet::new();
        local.block_on(&self.runtime, async {
            // Collect contacts with profile keys
            let contacts: Vec<_> = match manager.store().contacts().await {
                Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                Err(e) => {
                    warn!("Failed to load contacts for avatar fetch: {e}");
                    vec![]
                }
            };

            for contact in &contacts {
                if contact.name.is_empty() {
                    continue;
                }
                let avatar_file = avatars_dir.join(contact.uuid.to_string());
                if avatar_file.exists() {
                    continue;
                }
                // Resolve profile key: try contact field first, then store
                let profile_key =
                    if let Ok(key_bytes) = <Vec<u8> as TryInto<[u8; 32]>>::try_into(
                        contact.profile_key.clone(),
                    ) {
                        Some(ProfileKey::create(key_bytes))
                    } else {
                        let sid: ServiceId = Aci::from(contact.uuid).into();
                        manager
                            .store()
                            .profile_key(&sid)
                            .await
                            .ok()
                            .flatten()
                    };
                let Some(profile_key) = profile_key else {
                    continue;
                };
                match manager
                    .retrieve_profile_avatar_by_uuid(contact.uuid, profile_key)
                    .await
                {
                    Ok(Some(avatar_bytes)) if !avatar_bytes.is_empty() => {
                        if let Err(e) = std::fs::write(&avatar_file, &avatar_bytes) {
                            warn!("Failed to write avatar for {}: {e}", contact.uuid);
                        } else {
                            info!("Saved avatar for contact {}", contact.name);
                        }
                    }
                    Ok(_) => {} // No avatar set
                    Err(e) => {
                        warn!("Failed to fetch avatar for {}: {e}", contact.name);
                    }
                }
            }

            // Collect groups
            let groups: Vec<_> = match manager.store().groups().await {
                Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                Err(e) => {
                    warn!("Failed to load groups for avatar fetch: {e}");
                    vec![]
                }
            };

            for (master_key_bytes, group) in &groups {
                let group_id = hex::encode(master_key_bytes);
                let avatar_file = avatars_dir.join(&group_id);
                if avatar_file.exists() {
                    continue;
                }
                if group.avatar.is_empty() {
                    continue;
                }
                let context = GroupContextV2 {
                    master_key: Some(master_key_bytes.to_vec()),
                    revision: Some(group.revision),
                    ..Default::default()
                };
                match manager.retrieve_group_avatar(context).await {
                    Ok(Some(avatar_bytes)) if !avatar_bytes.is_empty() => {
                        if let Err(e) = std::fs::write(&avatar_file, &avatar_bytes) {
                            warn!("Failed to write group avatar for {}: {e}", group.title);
                        } else {
                            info!("Saved avatar for group {}", group.title);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!("Failed to fetch group avatar for {}: {e}", group.title);
                    }
                }
            }

            Ok(())
        })
    }

    /// Start receiving messages
    /// Spawns a dedicated thread with 8MB stack for Signal Protocol crypto operations.
    /// Guards against multiple concurrent receive threads.
    /// Call stop_receiving to stop.
    pub fn start_receiving(&self, listener: Box<dyn MessageListener>) -> Result<(), SignalError> {
        // If already receiving, don't disturb the existing loop
        if self.is_receiving.load(Ordering::SeqCst) {
            return Ok(());
        }

        // Atomically claim the receive slot
        if self.is_receiving.swap(true, Ordering::SeqCst) {
            return Ok(()); // Someone else claimed it between load and swap
        }

        self.stop_flag.store(false, Ordering::SeqCst);

        let manager_guard = self.manager.read();
        let manager = match manager_guard.as_ref() {
            Some(m) => m,
            None => {
                self.is_receiving.store(false, Ordering::SeqCst);
                return Err(SignalError::NotLinked);
            }
        };

        let my_user_id = match *self.user_id.read() {
            Some(id) => id,
            None => {
                self.is_receiving.store(false, Ordering::SeqCst);
                return Err(SignalError::NotLinked);
            }
        };

        // Wrap listener in Arc and store for shared access (get_messages, retry_download)
        let listener: Arc<dyn MessageListener> = Arc::from(listener);
        *self.listener.write() = Some(listener.clone());

        let stop_flag = self.stop_flag.clone();
        let is_receiving = self.is_receiving.clone();
        let self_listener = self.listener.clone();
        let manager_for_stream = manager.clone();
        let manager_for_attachments = manager.clone();
        let manager_for_signaling = manager.clone();
        let read_receipts = self.read_receipts.clone();
        let edited_messages = self.edited_messages.clone();
        let data_dir_for_receipts = self.data_dir.clone();
        let attachments_dir = self.data_dir.join("attachments");
        let _ = std::fs::create_dir_all(&attachments_dir);
        let avatars_dir = self.data_dir.join("avatars");
        let _ = std::fs::create_dir_all(&avatars_dir);
        let runtime_handle = self.runtime.handle().clone();
        let read_state = self.read_state.clone();
        let inflight = self.inflight_downloads.clone();
        let expiry_state = self.expiry.clone();

        self.start_expiry_task(manager, my_user_id);

        // Initialize call manager (ringrtc) — lazy, on first start_receiving
        let device_id = manager.device_id();
        let my_aci_uuid = my_user_id;

        // Initialize call manager if not already done
        let call_manager_arc: Option<Arc<tokio::sync::Mutex<HushCallManager>>>;
        let mut signaling_rx_opt: Option<tokio::sync::mpsc::UnboundedReceiver<OutgoingSignaling>> = None;

        if self.call_manager.get().is_some() {
            call_manager_arc = Some(self.call_manager.get().unwrap().clone());
        } else {
            match HushCallManager::new(u32::from(device_id)) {
                Ok(mut hcm) => {
                    // Wire up the callback bridge
                    let call_listener = self.call_listener.clone();
                    struct CallbackBridge {
                        listener: Arc<RwLock<Option<Arc<dyn CallEventListener>>>>,
                    }
                    impl crate::call_manager::CallEventCallback for CallbackBridge {
                        fn on_call_state(&self, peer_id: String, state: String, call_id: u64) {
                            if let Some(ref l) = *self.listener.read() {
                                l.on_call_state_changed(peer_id, state, call_id);
                            }
                        }
                        fn on_incoming_call(&self, peer_id: String, call_id: u64, is_video: bool) {
                            if let Some(ref l) = *self.listener.read() {
                                l.on_incoming_call(CallInfo {
                                    remote_peer_id: peer_id,
                                    call_id,
                                    is_video,
                                    direction: CallDirection::Incoming,
                                });
                            }
                        }
                        fn on_call_ended(&self, peer_id: String, reason: String) {
                            if let Some(ref l) = *self.listener.read() {
                                l.on_call_ended(peer_id, reason);
                            }
                        }
                    }
                    hcm.set_callback(Arc::new(CallbackBridge { listener: call_listener }));

                    // Take signaling_rx before wrapping in Mutex
                    signaling_rx_opt = hcm.take_signaling_rx();

                    let arc = Arc::new(tokio::sync::Mutex::new(hcm));
                    let _ = self.call_manager.set(arc.clone());
                    call_manager_arc = Some(arc);
                    info!("ringrtc CallManager initialized");
                }
                Err(e) => {
                    warn!("Failed to initialize call manager: {}. Calls will be unavailable.", e);
                    call_manager_arc = None;
                }
            }
        }

        let call_manager_for_receive = call_manager_arc.clone();

        std::thread::Builder::new()
            .name("signal-receive".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                const RED_ZONE: usize = 512 * 1024;
                const STACK_SIZE: usize = 8 * 1024 * 1024;

                stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
                    let local = tokio::task::LocalSet::new();
                    let runtime_handle_inner = runtime_handle.clone();
                    runtime_handle.block_on(local.run_until(async move {
                        info!("Starting message receive loop");

                        // Spawn outgoing call signaling send loop
                        if let Some(mut signaling_rx) = signaling_rx_opt {
                            let mut manager_for_sig = manager_for_signaling;
                            tokio::task::spawn_local(async move {
                                info!("Call signaling send loop started");
                                while let Some(out) = signaling_rx.recv().await {
                                    let call_msg = ringrtc_to_call_message(out.call_id, &out.message);
                                    let mut final_msg = call_msg;
                                    if let Some(dev) = out.receiver_device_id {
                                        final_msg.destination_device_id = Some(dev as u32);
                                    }
                                    match out.recipient_id.parse::<Uuid>() {
                                        Ok(uuid) => {
                                            let aci = Aci::from(uuid);
                                            let body = ContentBody::CallMessage(final_msg);
                                            let now = std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .unwrap_or_default()
                                                .as_millis() as u64;
                                            if let Err(e) = manager_for_sig
                                                .send_message(ServiceId::from(aci), body, now)
                                                .await
                                            {
                                                warn!("Failed to send call signaling: {}", e);
                                            }
                                        }
                                        Err(e) => {
                                            warn!("Invalid recipient UUID for signaling: {}", e);
                                        }
                                    }
                                }
                                info!("Call signaling send loop ended");
                            });
                        }

                        // Build group_identifier -> master_key_hex lookup for typing events.
                        // The TypingMessage proto carries group_identifier bytes, but channel IDs
                        // are hex-encoded master keys. This map bridges the two.
                        let mut group_id_to_channel: HashMap<Vec<u8>, String> = HashMap::new();
                        if let Ok(groups_iter) = manager_for_attachments.store().groups().await {
                            let groups: Vec<_> = groups_iter.filter_map(|r| r.ok()).collect();
                            for (master_key_bytes, _group) in &groups {
                                if master_key_bytes.len() == 32 {
                                    let mk: [u8; 32] = master_key_bytes.as_slice().try_into().unwrap();
                                    let gm = GroupMasterKey::new(mk);
                                    let params = GroupSecretParams::derive_from_master_key(gm);
                                    let gid = params.get_group_identifier();
                                    group_id_to_channel.insert(gid.to_vec(), hex::encode(master_key_bytes));
                                }
                            }
                        }
                        info!("Built group typing lookup with {} entries", group_id_to_channel.len());

                        // Channel ids of our groups, used to locate the thread a
                        // synced read refers to (read syncs name the message's
                        // sender, not its thread).
                        let group_channel_ids: Vec<String> =
                            group_id_to_channel.values().cloned().collect();

                        let mut manager_for_stream = manager_for_stream;
                        loop {
                            if stop_flag.load(Ordering::SeqCst) {
                                break;
                            }

                            listener.on_connection_state("connecting".into(), 0);
                            match manager_for_stream.receive_messages().await {
                                Ok(stream) => {
                                    // The server sends whatever queued up while we
                                    // were away, then QueueEmpty.
                                    listener.on_connection_state("syncing".into(), 0);
                                    let mut stream = Box::pin(stream);
                                    while let Some(received) = stream.next().await {
                                        if stop_flag.load(Ordering::SeqCst) {
                                            info!("Stop flag set, exiting receive loop");
                                            break;
                                        }
                                        if matches!(received, presage::model::messages::Received::QueueEmpty) {
                                            listener.on_connection_state("connected".into(), 0);
                                        }

                                        // Parse message inside stacker (crypto may need stack space).
                                        // Also pull out the disappearing timer the message carries.
                                        let (result, timer_seen) = stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
                                            match received {
                                                presage::model::messages::Received::Content(content) => {
                                                    // Route CallMessage to ringrtc before process_content
                                                    if let ContentBody::CallMessage(ref call_msg) = content.body {
                                                        if let Some(ref cm_arc) = call_manager_for_receive {
                                                            let sender_uuid = content.metadata.sender.raw_uuid();
                                                            let sender_device = u32::from(content.metadata.sender_device);

                                                            // Filter: ignore hangups for our own device
                                                            if !is_hangup_for_self(call_msg, u32::from(device_id)) {
                                                                // Check destination_device_id filter
                                                                let dominated = call_msg.destination_device_id
                                                                    .map(|d| d != u32::from(device_id))
                                                                    .unwrap_or(false);

                                                                if !dominated {
                                                                    if let Some(parsed) = call_message_to_ringrtc(call_msg) {
                                                                        // We need to get identity keys for the call
                                                                        // For now, use empty identity keys (ringrtc works without them for basic calls)
                                                                        let sender_identity = sender_uuid.as_bytes().to_vec();
                                                                        let receiver_identity = my_aci_uuid.as_bytes().to_vec();

                                                                        // Can't await inside stacker, so spawn a blocking task
                                                                        let cm = cm_arc.clone();
                                                                        let sid = sender_uuid.to_string();
                                                                        let rt = runtime_handle_inner.clone();
                                                                        rt.spawn(async move {
                                                                            let mut cm_guard = cm.lock().await;
                                                                            if let Err(e) = cm_guard.handle_incoming_signaling(
                                                                                &sid,
                                                                                sender_device,
                                                                                parsed.call_id,
                                                                                parsed.message,
                                                                                sender_identity,
                                                                                receiver_identity,
                                                                            ) {
                                                                                warn!("Failed to route signaling to ringrtc: {}", e);
                                                                            }
                                                                        });
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                    // Fall through to process_content for call history (missed call pills)
                                                    (
                                                        process_content(&content, my_user_id, None),
                                                        expiry::expire_timer_of(&content.body),
                                                    )
                                                }
                                                presage::model::messages::Received::QueueEmpty => {
                                                    info!("Message queue is empty");
                                                    (None, None)
                                                }
                                                presage::model::messages::Received::Contacts => {
                                                    info!("Received contacts sync");
                                                    (None, None)
                                                }
                                            }
                                        });

                                        // Handle reaction events
                                        if let Some(ProcessedContent::Reaction(reaction_event)) = &result {
                                            listener.on_reaction(reaction_event.clone());
                                            continue;
                                        }

                                        // Handle read receipts — persist sender + timestamps and notify JS
                                        if let Some(ProcessedContent::ReadReceipt { sender_id, timestamps }) = &result {
                                            {
                                                let mut receipts = read_receipts.write();
                                                for ts in timestamps {
                                                    let readers = receipts.entry(*ts).or_insert_with(Vec::new);
                                                    if !readers.contains(sender_id) {
                                                        readers.push(sender_id.clone());
                                                    }
                                                }
                                                save_read_receipts(&data_dir_for_receipts, &receipts);
                                            }
                                            listener.on_read_receipt(sender_id.clone(), timestamps.clone());
                                            continue;
                                        }

                                        // Handle read syncs from our own linked devices.
                                        // Reading a thread on the phone sends one of these; without
                                        // it the desktop badge stays lit until we open the thread.
                                        if let Some(ProcessedContent::ReadSync { entries }) = &result {
                                            // Collapse to the newest read timestamp per channel
                                            let mut per_channel: HashMap<String, u64> = HashMap::new();
                                            for (sender_aci, ts) in entries {
                                                let channel_id = match channel_for_synced_read(
                                                    &manager_for_attachments,
                                                    sender_aci,
                                                    *ts,
                                                    &group_channel_ids,
                                                )
                                                .await
                                                {
                                                    Some(c) => c,
                                                    None => {
                                                        debug!(
                                                            "Read sync for unknown message {} from {}, skipping",
                                                            ts, sender_aci
                                                        );
                                                        continue;
                                                    }
                                                };
                                                let entry = per_channel.entry(channel_id).or_insert(0);
                                                if *ts > *entry {
                                                    *entry = *ts;
                                                }
                                            }

                                            for (channel_id, up_to) in per_channel {
                                                let previous = {
                                                    let mut state = read_state.write();
                                                    let current =
                                                        state.get(&channel_id).copied().unwrap_or(0);
                                                    if up_to > current {
                                                        state.insert(channel_id.clone(), up_to);
                                                        save_read_state(&data_dir_for_receipts, &state);
                                                        Some(current)
                                                    } else {
                                                        None
                                                    }
                                                };
                                                let Some(previous) = previous else {
                                                    continue;
                                                };
                                                // Read elsewhere counts as read: start the
                                                // disappearing countdown here too
                                                start_read_countdowns(
                                                    manager_for_attachments.store(),
                                                    &expiry_state,
                                                    &channel_id,
                                                    previous,
                                                    up_to,
                                                    my_aci_uuid,
                                                )
                                                .await;
                                                let unread = count_unread_since(
                                                    &manager_for_attachments,
                                                    &channel_id,
                                                    up_to,
                                                    my_aci_uuid,
                                                )
                                                .await;
                                                info!(
                                                    "Read sync marked channel {} read up to {} ({} still unread)",
                                                    channel_id, up_to, unread
                                                );
                                                listener.on_read_sync(channel_id, unread);
                                            }
                                            continue;
                                        }

                                        // Handle typing indicators
                                        if let Some(ProcessedContent::Typing { group_id, sender_id, started }) = &result {
                                            let channel_id = if let Some(gid) = group_id {
                                                // Look up master key hex from group identifier
                                                match group_id_to_channel.get(gid) {
                                                    Some(ch) => ch.clone(),
                                                    None => {
                                                        warn!("Typing event for unknown group, skipping");
                                                        continue;
                                                    }
                                                }
                                            } else {
                                                // DM: channel_id is the sender UUID
                                                sender_id.clone()
                                            };
                                            listener.on_typing(channel_id, sender_id.clone(), *started);
                                            continue;
                                        }

                                        // Check cache only (no blocking downloads).
                                        // `edit_ts` is Some(stale duplicate timestamp) when this
                                        // is an edit, so we can reconcile the store below.
                                        let (mut message, pointers, raw_mentions, raw_previews, raw_quote, edit_ts) = match result {
                                            Some(ProcessedContent::Message(msg, ptrs, raw_mentions, raw_previews, raw_quote)) => (msg, ptrs, raw_mentions, raw_previews, raw_quote, None),
                                            Some(ProcessedContent::Edit(msg, ptrs, raw_mentions, raw_previews, raw_quote, edit_ts)) => (msg, ptrs, raw_mentions, raw_previews, raw_quote, Some(edit_ts)),
                                            _ => continue,
                                        };

                                        {
                                            for (idx, pointer) in pointers.iter().enumerate() {
                                                let (attachment, cache_key) =
                                                    check_attachment_cache(pointer, &attachments_dir);

                                                // Spawn background download for uncached
                                                if attachment.file_path.is_none() {
                                                    spawn_background_download(
                                                        &runtime_handle_inner,
                                                        manager_for_attachments.clone(),
                                                        pointer.clone(),
                                                        attachments_dir.clone(),
                                                        message.channel_id.clone(),
                                                        message.id.clone(),
                                                        idx as u32,
                                                        listener.clone(),
                                                        inflight.clone(),
                                                        cache_key,
                                                    );
                                                }
                                                message.attachments.push(attachment);
                                            }

                                            // Process link preview images
                                            for (idx, (mut preview, image_pointer)) in raw_previews.into_iter().enumerate() {
                                                if let Some(pointer) = image_pointer {
                                                    let (attachment, cache_key) =
                                                        check_attachment_cache(&pointer, &attachments_dir);
                                                    if attachment.file_path.is_some() {
                                                        preview.image = Some(attachment);
                                                    } else {
                                                        spawn_preview_image_download(
                                                            &runtime_handle_inner,
                                                            manager_for_attachments.clone(),
                                                            pointer,
                                                            attachments_dir.clone(),
                                                            message.channel_id.clone(),
                                                            message.id.clone(),
                                                            idx as u32,
                                                            listener.clone(),
                                                            inflight.clone(),
                                                            cache_key,
                                                        );
                                                    }
                                                }
                                                message.previews.push(preview);
                                            }

                                            // Resolve mentions and replace U+FFFC placeholders
                                            if !raw_mentions.is_empty() {
                                                let (body, mentions) =
                                                    resolve_body(message.body.as_deref(), &raw_mentions, &manager_for_attachments).await;
                                                message.body = body;
                                                message.mentions = mentions;
                                            }

                                            // Resolve quote author name
                                            if let Some((quote_id, ref author_aci, ref quote_text, ref quote_mentions)) = raw_quote {
                                                let author_name = if let Ok(uuid) = author_aci.parse::<Uuid>() {
                                                    if uuid == my_user_id {
                                                        Some("You".to_string())
                                                    } else {
                                                        let sid = ServiceId::from(Aci::from(uuid));
                                                        let (n, _) = resolve_contact_name_readonly(&manager_for_attachments, uuid, &sid).await;
                                                        if n.is_empty() { None } else { Some(n) }
                                                    }
                                                } else {
                                                    None
                                                };
                                                let (quote_text, quote_mentions) =
                                                    resolve_body(quote_text.as_deref(), quote_mentions, &manager_for_attachments).await;
                                                message.quote = Some(Quote {
                                                    id: quote_id,
                                                    author_id: author_aci.clone(),
                                                    author_name,
                                                    text: quote_text,
                                                    mentions: quote_mentions,
                                                });
                                            }

                                            // For incoming messages, look up sender name and emit channel update
                                            if !message.is_outgoing {
                                                let channel_id = message.channel_id.clone();
                                                let is_group = message.channel_id.len() == 64;

                                                // Look up real name and avatar from the store
                                                let (name, avatar_path, phone_number) = if is_group {
                                                    // Group: look up by master key
                                                    let name = if let Ok(key_bytes) = hex::decode(&channel_id) {
                                                        if let Ok(key) = <[u8; 32]>::try_from(key_bytes.as_slice()) {
                                                            manager_for_attachments.store().group(key).await
                                                                .ok().flatten().map(|g| g.title).unwrap_or_default()
                                                        } else { String::new() }
                                                    } else { String::new() };
                                                    let avatar_file = avatars_dir.join(&channel_id);
                                                    let avatar = if avatar_file.exists() {
                                                        Some(avatar_file.to_string_lossy().to_string())
                                                    } else { None };
                                                    (name, avatar, None)
                                                } else {
                                                    // Contact: look up by UUID with profile fallback
                                                    let (name, phone) = if let Ok(uuid) = channel_id.parse::<Uuid>() {
                                                        let sid = ServiceId::from(Aci::from(uuid));
                                                        let (n, p) = resolve_contact_name_readonly(&manager_for_attachments, uuid, &sid).await;
                                                        (n, p)
                                                    } else { (String::new(), None) };
                                                    let avatar_file = avatars_dir.join(&channel_id);
                                                    let avatar = if avatar_file.exists() {
                                                        Some(avatar_file.to_string_lossy().to_string())
                                                    } else { None };
                                                    (name, avatar, phone)
                                                };

                                                // Set sender_name on the message
                                                if is_group {
                                                    // For group messages, resolve the individual sender's name
                                                    if let Ok(sender_uuid) = message.sender_id.parse::<Uuid>() {
                                                        let sender_sid = ServiceId::from(Aci::from(sender_uuid));
                                                        let (sender_name, _) = resolve_contact_name_readonly(&manager_for_attachments, sender_uuid, &sender_sid).await;
                                                        // Only use the name if it's a real name, not a UUID fallback
                                                        if !sender_name.is_empty() && sender_name != sender_uuid.to_string() {
                                                            message.sender_name = Some(sender_name);
                                                        }
                                                    }
                                                } else if !name.is_empty() {
                                                    message.sender_name = Some(name.clone());
                                                }

                                                let expire_timer = channel_timer(&manager_for_attachments, &expiry_state, &channel_id).await;
                                                let state = read_state.read();
                                                let last_read = state.get(&channel_id).copied().unwrap_or(0);
                                                if message.timestamp > last_read {
                                                    drop(state);
                                                    listener.on_channel_updated(Channel {
                                                        id: channel_id,
                                                        name,
                                                        is_group,
                                                        unread_count: 0,
                                                        last_message: message.body.clone(),
                                                        last_message_timestamp: Some(message.timestamp),
                                                        avatar_path,
                                                        phone_number,
                                                        expire_timer,
                                                    });
                                                }
                                            }

                                            // Reconcile the store for edits. presage saves the
                                            // edited content under the edit's OWN timestamp instead
                                            // of replacing the original, leaving a duplicate row.
                                            // Move the edited content back onto the original
                                            // timestamp, delete the duplicate, and persist the
                                            // edited flag so it survives restarts.
                                            if let Some(edit_ts) = edit_ts {
                                                let target_ts = message.timestamp;
                                                if let Some(thread) = thread_from_channel_id(&message.channel_id) {
                                                    let mut store = manager_for_attachments.store().clone();
                                                    if let Ok(Some(mut edited_content)) = store.message(&thread, edit_ts).await {
                                                        edited_content.metadata.timestamp = target_ts;
                                                        if let Err(e) = store.save_message(&thread, edited_content).await {
                                                            warn!("Failed to re-save edited message at original ts: {}", e);
                                                        }
                                                    }
                                                    if let Err(e) = store.delete_message(&thread, edit_ts).await {
                                                        warn!("Failed to delete duplicate edit row: {}", e);
                                                    }
                                                }
                                                let mut edited = edited_messages.write();
                                                edited.insert(target_ts);
                                                save_edited_messages(&data_dir_for_receipts, &edited);
                                            }

                                            // Follow the chat's disappearing timer, and start the
                                            // countdown for messages we sent from another device.
                                            // Incoming ones start when they're read.
                                            if let Some(seconds) = timer_seen {
                                                if expiry_state.observe_timer(&message.channel_id, message.timestamp, seconds) {
                                                    listener.on_expire_timer_changed(message.channel_id.clone(), seconds);
                                                }
                                            }
                                            if message.is_outgoing
                                                && message.message_type != MessageType::TimerUpdate
                                                && message.expire_timer > 0
                                            {
                                                let due = message.timestamp + message.expire_timer as u64 * 1000;
                                                expiry_state.schedule(&message.channel_id, message.timestamp, due);
                                            }

                                            listener.on_message(message);
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!("Error receiving messages: {}", e);
                                    listener.on_error(e.to_string());
                                }
                            }

                            // Stream ended (disconnected) — wait before retry
                            if stop_flag.load(Ordering::SeqCst) {
                                break;
                            }
                            info!("Receive stream ended, reconnecting in 5 seconds...");
                            listener.on_connection_state("offline".into(), 5);
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }

                        info!("Message receive loop ended");
                    }));
                });

                // Clear the guard so a new receive thread can be spawned
                is_receiving.store(false, Ordering::SeqCst);
                // Clear the shared listener
                *self_listener.write() = None;
            })
            .map_err(|e| {
                self.is_receiving.store(false, Ordering::SeqCst);
                SignalError::InternalError {
                    message: format!("Failed to spawn receive thread: {}", e),
                }
            })?;

        Ok(())
    }

    /// Stop receiving messages
    pub fn stop_receiving(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        // Clear the shared listener (in-flight tasks hold their own Arc clones)
        *self.listener.write() = None;
        info!("Stop receiving requested");
    }

    /// Unlink this device and clear all local data
    pub fn unlink(&self) -> Result<(), SignalError> {
        // 1. Stop receiving messages
        self.stop_receiving();
        // 2. Reset receive guards so a fresh start_receiving() works after re-linking
        self.is_receiving.store(false, Ordering::SeqCst);
        // 3. Drop the presage manager
        *self.manager.write() = None;
        // 3. Clear user_id
        *self.user_id.write() = None;
        // 4. Clear in-memory state
        *self.read_state.write() = HashMap::new();
        *self.read_receipts.write() = HashMap::new();
        *self.edited_messages.write() = HashSet::new();
        *self.inflight_downloads.write() = HashSet::new();
        self.expiry.stop();
        self.expiry.clear();
        // 5. Delete database file
        let _ = std::fs::remove_file(&self.store_path);
        // 6. Delete data subdirectories (attachments, avatars)
        let _ = std::fs::remove_dir_all(self.data_dir.join("attachments"));
        let _ = std::fs::remove_dir_all(self.data_dir.join("avatars"));
        // 7. Delete persisted JSON files
        let _ = std::fs::remove_file(self.data_dir.join("read_state.json"));
        let _ = std::fs::remove_file(self.data_dir.join("read_receipts.json"));
        let _ = std::fs::remove_file(self.data_dir.join("edited_messages.json"));
        info!("Device unlinked, all data cleared");
        Ok(())
    }

    /// Send an emoji reaction to a message
    pub fn send_reaction(
        &self,
        channel_id: String,
        emoji: String,
        target_timestamp: u64,
        remove: bool,
    ) -> Result<(), SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;

                let reaction = presage::proto::data_message::Reaction {
                    emoji: Some(emoji),
                    remove: Some(remove),
                    target_sent_timestamp: Some(target_timestamp),
                    ..Default::default()
                };

                let data_message = DataMessage {
                    reaction: Some(reaction),
                    timestamp: Some(timestamp),
                    ..Default::default()
                };

                if channel_id.len() == 64 {
                    let master_key_bytes =
                        hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                            message: "Invalid group ID".to_string(),
                        })?;

                    let mut data_message = data_message;
                    data_message.group_v2 = Some(GroupContextV2 {
                        master_key: Some(master_key_bytes.clone()),
                        revision: Some(0),
                        ..Default::default()
                    });

                    // presage handles sync messages internally
                    manager
                        .send_message_to_group(&master_key_bytes, data_message.clone(), timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                } else {
                    let recipient_uuid: Uuid =
                        channel_id.parse().map_err(|_| SignalError::ParseError {
                            message: "Invalid UUID".to_string(),
                        })?;

                    let recipient_aci = Aci::from(recipient_uuid);
                    // presage handles sync messages internally
                    let body = ContentBody::DataMessage(data_message.clone());
                    manager
                        .send_message(recipient_aci, body, timestamp)
                        .await
                        .map_err(|e| SignalError::SendFailed {
                            message: e.to_string(),
                        })?;
                }

                info!(
                    "Sent reaction {} to message {} in channel {}",
                    if remove { "(remove)" } else { "" },
                    target_timestamp,
                    channel_id
                );
                Ok(())
            })
        })
    }

    /// Mark a channel as read up to the given timestamp.
    /// Updates the persisted read state and returns the updated unread count (always 0).
    pub fn mark_as_read(&self, channel_id: String, up_to_timestamp: u64) -> Result<(), SignalError> {
        let previous = {
            let mut state = self.read_state.write();
            let current = state.get(&channel_id).copied().unwrap_or(0);
            if up_to_timestamp > current {
                state.insert(channel_id.clone(), up_to_timestamp);
                save_read_state(&self.data_dir, &state);
            }
            current
        };
        info!("Marked channel {} as read up to {}", channel_id, up_to_timestamp);

        // Reading starts the countdown on incoming disappearing messages
        if up_to_timestamp > previous {
            let store = self.manager.read().as_ref().map(|m| m.store().clone());
            let my_user_id = *self.user_id.read();
            if let (Some(store), Some(my_user_id)) = (store, my_user_id) {
                let local = tokio::task::LocalSet::new();
                local.block_on(&self.runtime, start_read_countdowns(
                    &store,
                    &self.expiry,
                    &channel_id,
                    previous,
                    up_to_timestamp,
                    my_user_id,
                ));
            }
        }
        Ok(())
    }

    /// Change a 1:1 chat's disappearing-messages timer (0 turns it off).
    /// Returns the "you set the timer" notice to show in the chat. A group's
    /// timer lives in the group's server-side state, which Hush can't modify yet.
    pub fn set_expire_timer(&self, channel_id: String, seconds: u32) -> Result<Message, SignalError> {
        if channel_id.len() == 64 {
            return Err(SignalError::InternalError {
                message: "Changing a group's disappearing messages timer isn't supported yet".to_string(),
            });
        }
        let recipient_uuid: Uuid = channel_id.parse().map_err(|_| SignalError::ParseError {
            message: "Invalid UUID".to_string(),
        })?;

        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;
        let my_user_id = self.user_id.read().ok_or(SignalError::NotLinked)?;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        let timestamp = expiry::now_ms();
        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                // An explicit timer makes presage bump the timer version, which
                // is what tells the other devices this is a deliberate change
                let data_message = DataMessage {
                    flags: Some(expiry::EXPIRATION_TIMER_UPDATE),
                    expire_timer: Some(seconds),
                    timestamp: Some(timestamp),
                    ..Default::default()
                };
                manager
                    .send_message(
                        Aci::from(recipient_uuid),
                        ContentBody::DataMessage(data_message),
                        timestamp,
                    )
                    .await
                    .map_err(|e| SignalError::SendFailed {
                        message: e.to_string(),
                    })
            })
        })?;
        drop(manager_guard);

        info!("Set disappearing timer for {} to {}s", channel_id, seconds);
        if self.expiry.observe_timer(&channel_id, timestamp, seconds) {
            if let Some(listener) = self.listener.read().clone() {
                listener.on_expire_timer_changed(channel_id.clone(), seconds);
            }
        }
        Ok(timer_update_message(
            timestamp,
            channel_id,
            my_user_id.to_string(),
            true,
            seconds,
        ))
    }

    /// Get all sessions in the database, grouped by address, with contact names where known.
    pub fn get_all_sessions(&self) -> Result<Vec<SessionInfo>, SignalError> {
        let manager_guard = self.manager.read();
        let manager = manager_guard.as_ref().ok_or(SignalError::NotLinked)?;
        let my_user_id = self.user_id.read();

        let local = tokio::task::LocalSet::new();
        local.block_on(&self.runtime, async {
            // Build a name lookup from contacts + profiles
            let mut name_map: HashMap<String, String> = HashMap::new();
            if let Ok(contacts_iter) = manager.store().contacts().await {
                for contact_result in contacts_iter {
                    if let Ok(contact) = contact_result {
                        if !contact.name.is_empty() {
                            name_map.insert(contact.uuid.to_string(), contact.name.clone());
                        }
                    }
                }
            }
            // Also check profiles table for names not in contacts
            let db_path_str = self.store_path.to_string_lossy().to_string();
            if let Ok(profile_output) = std::process::Command::new("sqlite3")
                .arg(&db_path_str)
                .arg("SELECT lower(hex(uuid)), given_name, family_name FROM profiles WHERE given_name IS NOT NULL AND given_name != '';")
                .output()
            {
                let profile_stdout = String::from_utf8_lossy(&profile_output.stdout);
                for line in profile_stdout.lines() {
                    let parts: Vec<&str> = line.split('|').collect();
                    if parts.len() >= 2 {
                        // Convert hex UUID to dashed format
                        let hex = parts[0];
                        if hex.len() == 32 {
                            let uuid_str = format!(
                                "{}-{}-{}-{}-{}",
                                &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]
                            );
                            if !name_map.contains_key(&uuid_str) {
                                let mut name = parts[1].to_string();
                                if parts.len() >= 3 && !parts[2].is_empty() {
                                    name.push(' ');
                                    name.push_str(parts[2]);
                                }
                                name_map.insert(uuid_str, name);
                            }
                        }
                    }
                }
            }

            // Query distinct session addresses directly from the DB
            let db_path = self.store_path.to_string_lossy().to_string();
            let output = std::process::Command::new("sqlite3")
                .arg(&db_path)
                .arg("SELECT address, COUNT(*) FROM sessions WHERE identity = 'aci' GROUP BY address ORDER BY address;")
                .output()
                .map_err(|e| SignalError::InternalError {
                    message: format!("Failed to query sessions: {}", e),
                })?;

            let stdout = String::from_utf8_lossy(&output.stdout);
            let mut sessions = Vec::new();

            for line in stdout.lines() {
                let parts: Vec<&str> = line.split('|').collect();
                if parts.len() == 2 {
                    let address = parts[0].to_string();
                    let device_count: u32 = parts[1].parse().unwrap_or(0);

                    let is_self = match *my_user_id {
                        Some(my_id) => address == my_id.to_string(),
                        None => false,
                    };

                    let contact_name = name_map.get(&address).cloned();

                    sessions.push(SessionInfo {
                        address,
                        device_count,
                        contact_name,
                        is_self,
                    });
                }
            }

            // Sort: self first, then named contacts, then unknown by address
            sessions.sort_by(|a, b| {
                match (a.is_self, b.is_self) {
                    (true, false) => return std::cmp::Ordering::Less,
                    (false, true) => return std::cmp::Ordering::Greater,
                    _ => {}
                }
                match (&a.contact_name, &b.contact_name) {
                    (Some(na), Some(nb)) => na.cmp(nb),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.address.cmp(&b.address),
                }
            });

            Ok(sessions)
        })
    }

    /// Reset the encrypted session with a contact.
    /// Sends an END_SESSION message so the remote side resets their session,
    /// then deletes local session records to force a fresh key exchange.
    pub fn reset_session(&self, channel_id: String) -> Result<(), SignalError> {
        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;

        let uuid: Uuid = channel_id.parse().map_err(|_| SignalError::ParseError {
            message: "Invalid UUID".to_string(),
        })?;

        let service_id = ServiceId::from(Aci::from(uuid));

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;

                // 1. Send END_SESSION to all of the recipient's devices
                info!("Sending session reset (END_SESSION) to {}", channel_id);
                manager
                    .send_session_reset(&service_id, timestamp)
                    .await
                    .map_err(|e| SignalError::SendFailed {
                        message: format!("Failed to send session reset: {}", e),
                    })?;
                info!("Session reset sent to {}", channel_id);

                // 2. Delete local session records so incoming messages
                //    trigger a fresh PreKey exchange
                use presage::libsignal_service::session_store::SessionStoreExt;
                use presage::store::Store;
                let deleted = manager
                    .store()
                    .aci_protocol_store()
                    .delete_all_sessions(&service_id)
                    .await
                    .map_err(|e| SignalError::InternalError {
                        message: format!("Failed to delete local sessions: {:?}", e),
                    })?;
                info!("Deleted {} local sessions for {}", deleted, channel_id);

                Ok(())
            })
        })
    }

    /// Send a read receipt for the given message timestamps to a specific sender.
    /// For group messages, receipts go to individual senders, not the group.
    pub fn send_read_receipt(
        &self,
        sender_uuid: String,
        timestamps: Vec<u64>,
    ) -> Result<(), SignalError> {
        if timestamps.is_empty() {
            return Ok(());
        }

        let mut manager_guard = self.manager.write();
        let manager = manager_guard.as_mut().ok_or(SignalError::NotLinked)?;

        let recipient: Uuid = sender_uuid.parse().map_err(|_| SignalError::ParseError {
            message: "Invalid sender UUID".to_string(),
        })?;

        let receipt = ReceiptMessage {
            r#type: Some(receipt_message::Type::Read as i32),
            timestamp: timestamps.clone(),
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        const RED_ZONE: usize = 512 * 1024;
        const STACK_SIZE: usize = 8 * 1024 * 1024;

        stacker::maybe_grow(RED_ZONE, STACK_SIZE, || {
            let local = tokio::task::LocalSet::new();
            local.block_on(&self.runtime, async {
                let recipient_aci = Aci::from(recipient);
                manager
                    .send_message(recipient_aci, ContentBody::ReceiptMessage(receipt), now)
                    .await
                    .map_err(|e| SignalError::SendFailed {
                        message: format!("Failed to send read receipt: {}", e),
                    })?;
                info!("Sent read receipt for {} timestamps to {}", timestamps.len(), sender_uuid);

                // Send sync read message to our own devices so they clear unread indicators
                let own_aci = Aci::from(manager.registration_data().service_ids.aci);
                let sync = SyncMessage {
                    read: timestamps.iter().map(|&ts| sync_message::Read {
                        sender_aci: Some(sender_uuid.clone()),
                        timestamp: Some(ts),
                        sender_aci_binary: None,
                    }).collect(),
                    ..SyncMessage::default()
                };
                if let Err(e) = manager
                    .send_message(own_aci, ContentBody::SynchronizeMessage(sync), now)
                    .await
                {
                    warn!("Failed to send sync read message: {}", e);
                }

                Ok(())
            })
        })
    }
    /// Retry downloading a specific attachment for a message.
    /// Re-reads the message from the store by timestamp, extracts the pointer,
    /// and spawns a background download.
    pub fn retry_download(
        &self,
        channel_id: String,
        message_id: String,
        attachment_index: u32,
    ) -> Result<(), SignalError> {
        let manager_guard = self.manager.read();
        let manager = manager_guard.as_ref().ok_or(SignalError::NotLinked)?;
        let listener_guard = self.listener.read();
        let listener = listener_guard.as_ref().ok_or(SignalError::InternalError {
            message: "No active listener — call startReceiving first".to_string(),
        })?.clone();
        let attachments_dir = self.data_dir.join("attachments");
        let _ = std::fs::create_dir_all(&attachments_dir);
        let inflight = self.inflight_downloads.clone();
        let runtime_handle = self.runtime.handle().clone();

        let local = tokio::task::LocalSet::new();
        local.block_on(&self.runtime, async {
            let thread = if channel_id.len() == 64 {
                let key_bytes = hex::decode(&channel_id).map_err(|_| SignalError::ParseError {
                    message: "Invalid group ID".to_string(),
                })?;
                let key: [u8; 32] = key_bytes.try_into().map_err(|_| SignalError::ParseError {
                    message: "Invalid group key length".to_string(),
                })?;
                Thread::Group(key)
            } else {
                let uuid: Uuid = channel_id.parse().map_err(|_| SignalError::ParseError {
                    message: "Invalid UUID".to_string(),
                })?;
                Thread::Contact(ServiceId::from(Aci::from(uuid)))
            };

            // Find the message by timestamp (message_id == timestamp string)
            let target_ts: u64 = message_id.parse().map_err(|_| SignalError::ParseError {
                message: "Invalid message ID (expected timestamp)".to_string(),
            })?;

            if let Ok(iter) = manager.store().messages(&thread, ..).await {
                for result in iter {
                    if let Ok(content) = result {
                        if content.metadata.timestamp == target_ts {
                            // Extract the attachment pointer
                            let pointers = match &content.body {
                                ContentBody::DataMessage(dm) => &dm.attachments,
                                ContentBody::SynchronizeMessage(sync) => {
                                    if let Some(sent) = &sync.sent {
                                        if let Some(dm) = &sent.message {
                                            &dm.attachments
                                        } else {
                                            return Err(SignalError::InternalError {
                                                message: "No data message in sync".to_string(),
                                            });
                                        }
                                    } else {
                                        return Err(SignalError::InternalError {
                                            message: "No sent message in sync".to_string(),
                                        });
                                    }
                                }
                                _ => {
                                    return Err(SignalError::InternalError {
                                        message: "Unexpected content body type".to_string(),
                                    });
                                }
                            };

                            let idx = attachment_index as usize;
                            if idx >= pointers.len() {
                                return Err(SignalError::InternalError {
                                    message: format!(
                                        "Attachment index {} out of range ({})",
                                        idx,
                                        pointers.len()
                                    ),
                                });
                            }

                            let pointer = &pointers[idx];
                            let (_, cache_key) = check_attachment_cache(pointer, &attachments_dir);

                            spawn_background_download(
                                &runtime_handle,
                                manager.clone(),
                                pointer.clone(),
                                attachments_dir,
                                channel_id,
                                message_id,
                                attachment_index,
                                listener,
                                inflight,
                                cache_key,
                            );

                            return Ok(());
                        }
                    }
                }
            }

            Err(SignalError::InternalError {
                message: format!("Message {} not found in channel {}", message_id, channel_id),
            })
        })
    }

    // ---- Call methods ----

    /// Set the call event listener (called from Swift)
    pub fn set_call_listener(&self, listener: Box<dyn CallEventListener>) {
        let listener: Arc<dyn CallEventListener> = Arc::from(listener);
        *self.call_listener.write() = Some(listener);
        info!("Call event listener set");
    }


    /// Start an outgoing call to a contact
    pub fn start_call(&self, channel_id: String, is_video: bool) -> Result<(), SignalError> {
        let cm_arc = self.call_manager.get().ok_or(SignalError::InternalError {
            message: "Call manager not initialized. Call startReceiving first.".to_string(),
        })?;

        let cm_arc = cm_arc.clone();
        self.runtime.spawn(async move {
            let mut cm = cm_arc.lock().await;
            if let Err(e) = cm.start_outgoing_call(&channel_id, is_video) {
                warn!("Failed to start call: {}", e);
            }
        });
        Ok(())
    }

    /// Accept an incoming call
    pub fn accept_call(&self, call_id: u64) -> Result<(), SignalError> {
        let cm_arc = self.call_manager.get().ok_or(SignalError::InternalError {
            message: "Call manager not initialized.".to_string(),
        })?;

        let cm_arc = cm_arc.clone();
        self.runtime.spawn(async move {
            let mut cm = cm_arc.lock().await;
            if let Err(e) = cm.accept_call(CallId::new(call_id)) {
                warn!("Failed to accept call: {}", e);
            }
        });
        Ok(())
    }

    /// Hang up the current call
    pub fn hangup_call(&self) -> Result<(), SignalError> {
        let cm_arc = self.call_manager.get().ok_or(SignalError::InternalError {
            message: "Call manager not initialized.".to_string(),
        })?;

        let cm_arc = cm_arc.clone();
        self.runtime.spawn(async move {
            let mut cm = cm_arc.lock().await;
            if let Err(e) = cm.hangup() {
                warn!("Failed to hangup: {}", e);
            }
        });
        Ok(())
    }

    /// Toggle microphone mute
    pub fn set_call_muted(&self, muted: bool) -> Result<(), SignalError> {
        let cm_arc = self.call_manager.get().ok_or(SignalError::InternalError {
            message: "Call manager not initialized.".to_string(),
        })?;

        let cm_arc = cm_arc.clone();
        self.runtime.spawn(async move {
            let cm = cm_arc.lock().await;
            cm.set_muted(muted);
        });
        Ok(())
    }
}

impl SignalClient {
    /// Start the disappearing countdown on a message we just sent.
    fn track_sent(&self, channel_id: &str, timestamp: u64, expire_timer: u32) {
        if expire_timer > 0 {
            let due = timestamp + expire_timer as u64 * 1000;
            self.expiry.schedule(channel_id, timestamp, due);
        }
    }

    /// Spawn the task that deletes disappearing messages (once per link).
    fn start_expiry_task(&self, manager: &PresageManager, my_user_id: Uuid) {
        if self.expiry.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let task = ExpiryTask {
            store: manager.store().clone(),
            store_path: self.store_path.clone(),
            data_dir: self.data_dir.clone(),
            attachments_dir: self.data_dir.join("attachments"),
            expiry: self.expiry.clone(),
            generation: self.expiry.generation.load(Ordering::SeqCst),
            my_user_id,
            read_state: self.read_state.clone(),
            read_receipts: self.read_receipts.clone(),
            edited_messages: self.edited_messages.clone(),
            listener: self.listener.clone(),
        };
        let runtime_handle = self.runtime.handle().clone();
        let spawned = std::thread::Builder::new()
            .name("hush-expiry".to_string())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let local = tokio::task::LocalSet::new();
                runtime_handle.block_on(local.run_until(task.run()));
            });
        if let Err(e) = spawned {
            warn!("Failed to spawn expiry thread: {}", e);
            self.expiry.running.store(false, Ordering::SeqCst);
        }
    }
}

/// Deletes disappearing messages once their timers run out.
struct ExpiryTask {
    store: SqliteStore,
    store_path: PathBuf,
    data_dir: PathBuf,
    attachments_dir: PathBuf,
    expiry: Arc<Expiry>,
    /// The `Expiry::generation` this task was started under
    generation: u64,
    my_user_id: Uuid,
    read_state: Arc<RwLock<HashMap<String, u64>>>,
    read_receipts: Arc<RwLock<HashMap<u64, Vec<String>>>>,
    edited_messages: Arc<RwLock<HashSet<u64>>>,
    listener: Arc<RwLock<Option<Arc<dyn MessageListener>>>>,
}

impl ExpiryTask {
    async fn run(self) {
        self.scan().await;

        // Longest we sleep without re-checking. tokio's clock doesn't advance
        // while the Mac is asleep, so one long sleep could overshoot by hours.
        const MAX_SLEEP_MS: u64 = 60_000;

        while self.expiry.generation.load(Ordering::SeqCst) == self.generation {
            let mut by_channel: HashMap<String, Vec<u64>> = HashMap::new();
            for (channel_id, ts) in self.expiry.take_due(expiry::now_ms()) {
                by_channel.entry(channel_id).or_default().push(ts);
            }
            for (channel_id, timestamps) in by_channel {
                self.delete(&channel_id, timestamps).await;
            }

            let wait = self
                .expiry
                .next_due()
                .map_or(MAX_SLEEP_MS, |due| due.saturating_sub(expiry::now_ms()))
                .min(MAX_SLEEP_MS);
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(wait)) => {}
                _ = self.expiry.wake.notified() => {}
            }
        }
        info!("Expiry task stopped");
    }

    /// Learn each chat's timer from its messages, delete whatever ran out
    /// while Hush was closed, and queue everything else that has a countdown.
    async fn scan(&self) {
        let now = expiry::now_ms();
        let mut queued = 0usize;
        let mut deleted_any = false;
        for channel_id in thread_channel_ids(&self.store_path) {
            let Some(thread) = thread_from_channel_id(&channel_id) else {
                continue;
            };
            let Ok(messages) = self.store.messages(&thread, ..).await else {
                continue;
            };
            let last_read_ts = self.read_state.read().get(&channel_id).copied().unwrap_or(0);
            let mut overdue = Vec::new();
            // Newest first, so the first timer we see is the current one
            for content in messages.flatten() {
                let ts = content.metadata.timestamp;
                if let Some(dm) = expiry::data_message_of(&content.body) {
                    if let (Some(seconds), None) = (dm.expire_timer, &dm.reaction) {
                        if self.expiry.observe_timer(&channel_id, ts, seconds) {
                            if let Some(listener) = self.listener.read().clone() {
                                listener.on_expire_timer_changed(channel_id.clone(), seconds);
                            }
                        }
                    }
                }
                let timer = expiry::disappearing_timer_of(&content.body);
                let is_outgoing = content.metadata.sender.raw_uuid() == self.my_user_id;
                match expiry::expires_at(&self.expiry, &channel_id, ts, timer, is_outgoing, last_read_ts) {
                    Some(due) if due <= now => overdue.push(ts),
                    Some(due) => {
                        self.expiry.schedule(&channel_id, ts, due);
                        queued += 1;
                    }
                    None => {}
                }
            }
            if !overdue.is_empty() {
                self.delete(&channel_id, overdue).await;
                deleted_any = true;
            }
        }
        info!("Expiry scan done, {} disappearing message(s) queued", queued);

        if deleted_any {
            match expiry::compact(&self.store_path) {
                Ok(()) => info!("Compacted the database after expiring messages"),
                Err(e) => warn!("Failed to compact the database: {}", e),
            }
        }
    }

    /// Delete messages from a chat along with their downloaded attachments.
    async fn delete(&self, channel_id: &str, timestamps: Vec<u64>) {
        let Some(thread) = thread_from_channel_id(channel_id) else {
            return;
        };

        // Find the attachment files before the rows that point at them go
        let mut files = Vec::new();
        for ts in &timestamps {
            let Ok(Some(content)) = self.store.message(&thread, *ts).await else {
                continue;
            };
            let Some(dm) = expiry::data_message_of(&content.body) else {
                continue;
            };
            let preview_images = dm.preview.iter().filter_map(|p| p.image.as_ref());
            for pointer in dm.attachments.iter().chain(preview_images) {
                if let (Attachment { file_path: Some(path), .. }, _) =
                    check_attachment_cache(pointer, &self.attachments_dir)
                {
                    files.push(path);
                }
            }
        }

        let key = match &thread {
            Thread::Group(key) => expiry::ThreadKey::Group(key.to_vec()),
            Thread::Contact(service_id) => {
                expiry::ThreadKey::Contact(service_id.raw_uuid().as_bytes().to_vec())
            }
        };
        match expiry::secure_delete_messages(&self.store_path, key, &timestamps) {
            Ok(count) => info!("Deleted {} disappearing message(s) in {}", count, channel_id),
            Err(e) => {
                // Try again in a minute; get_messages already hides them
                warn!("Failed to delete disappearing messages in {}: {}", channel_id, e);
                let retry_at = expiry::now_ms() + 60_000;
                for ts in &timestamps {
                    self.expiry.schedule(channel_id, *ts, retry_at);
                }
                return;
            }
        }

        // The file plus what Hush derives from it next to it on disk
        for file in &files {
            let _ = std::fs::remove_file(file);
            let _ = std::fs::remove_file(format!("{file}.thumb.jpg"));
            let _ = std::fs::remove_file(format!("{file}.transcription.json"));
        }

        {
            let mut receipts = self.read_receipts.write();
            let before = receipts.len();
            for ts in &timestamps {
                receipts.remove(ts);
            }
            if receipts.len() != before {
                save_read_receipts(&self.data_dir, &receipts);
            }
        }
        {
            let mut edited = self.edited_messages.write();
            let before = edited.len();
            for ts in &timestamps {
                edited.remove(ts);
            }
            if edited.len() != before {
                save_edited_messages(&self.data_dir, &edited);
            }
        }
        self.expiry.forget(channel_id, &timestamps);

        if let Some(listener) = self.listener.read().clone() {
            listener.on_messages_expired(
                channel_id.to_string(),
                timestamps.iter().map(|ts| ts.to_string()).collect(),
                files,
            );
        }
    }
}

/// Channel ids (hex master key or contact UUID) of every thread in the store.
fn thread_channel_ids(store_path: &std::path::Path) -> Vec<String> {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        store_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return vec![];
    };
    let Ok(mut stmt) = conn.prepare("SELECT group_master_key, recipient_id FROM threads") else {
        return vec![];
    };
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Option<Vec<u8>>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
    });
    let Ok(rows) = rows else {
        return vec![];
    };
    let ids = rows
        .filter_map(|r| r.ok())
        .filter_map(|(group_key, recipient)| match group_key {
            Some(key) if key.len() == 32 => Some(hex::encode(key)),
            Some(_) => None,
            None => recipient
                .and_then(|r| Uuid::from_slice(&r).ok())
                .map(|u| u.to_string()),
        })
        .collect();
    ids
}

/// A chat's current disappearing-messages timer in seconds (0 = off).
/// presage's contact record is authoritative for 1:1 chats since it follows
/// timer versions; groups, and contacts presage hasn't saved, fall back to
/// the timer we've tracked from messages.
async fn channel_timer(manager: &PresageManager, expiry: &Expiry, channel_id: &str) -> u32 {
    match saved_contact_timer(manager, channel_id).await {
        Some(seconds) => seconds,
        None => expiry.tracked_timer(channel_id).unwrap_or(0),
    }
}

/// The timer on presage's contact record for a 1:1 chat, if it has one.
async fn saved_contact_timer(manager: &PresageManager, channel_id: &str) -> Option<u32> {
    if channel_id.len() == 64 {
        return None;
    }
    let uuid: Uuid = channel_id.parse().ok()?;
    let service_id = ServiceId::from(Aci::from(uuid));
    let contact = manager.store().contact_by_id(&service_id).await.ok()??;
    Some(contact.expire_timer)
}

/// Put the chat's disappearing timer on an outgoing message and return it.
/// presage fills it in itself for contacts it has saved, but its store drops
/// group timers, and without one the recipients' copies would never disappear.
async fn apply_outgoing_timer(
    manager: &PresageManager,
    expiry: &Expiry,
    channel_id: &str,
    data_message: &mut DataMessage,
) -> u32 {
    if let Some(seconds) = saved_contact_timer(manager, channel_id).await {
        return seconds;
    }
    // Left unset if we've never seen a timer, rather than claiming "off"
    data_message.expire_timer = expiry.tracked_timer(channel_id);
    data_message.expire_timer.unwrap_or(0)
}

/// Start the disappearing countdown on incoming messages that were just read:
/// those in `channel_id` newer than `previous_read_ts`, up to `up_to_ts`.
async fn start_read_countdowns(
    store: &SqliteStore,
    expiry: &Expiry,
    channel_id: &str,
    previous_read_ts: u64,
    up_to_ts: u64,
    my_user_id: Uuid,
) {
    let Some(thread) = thread_from_channel_id(channel_id) else {
        return;
    };
    let Ok(messages) = store.messages(&thread, (previous_read_ts + 1)..=up_to_ts).await else {
        return;
    };
    let read_at = expiry::now_ms();
    let mut started = Vec::new();
    for content in messages.flatten() {
        let timer = expiry::disappearing_timer_of(&content.body);
        let ts = content.metadata.timestamp;
        if timer == 0
            || content.metadata.sender.raw_uuid() == my_user_id
            || expiry.read_at(channel_id, ts).is_some()
        {
            continue;
        }
        expiry.schedule(channel_id, ts, read_at + timer as u64 * 1000);
        started.push(ts);
    }
    expiry.record_reads(channel_id, &started, read_at);
}

/// Check the filesystem cache for an attachment. Returns (Attachment, cache_key).
/// `file_path` is `Some` if cached on disk, `None` otherwise. No network call.
fn check_attachment_cache(
    pointer: &AttachmentPointer,
    attachments_dir: &std::path::Path,
) -> (Attachment, String) {
    let content_type = pointer
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let file_name = pointer.file_name.clone();
    let width = pointer.width;
    let height = pointer.height;
    let size = pointer.size;

    let cache_key = if let Some(digest) = &pointer.digest {
        hex::encode(digest)
    } else {
        match &pointer.attachment_identifier {
            Some(AttachmentIdentifier::CdnId(id)) => format!("cdn_{}", id),
            Some(AttachmentIdentifier::CdnKey(key)) => {
                format!("key_{}", key.replace('/', "_"))
            }
            None => format!(
                "unknown_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            ),
        }
    };

    let file_path = cached_attachment_path(
        attachments_dir,
        &cache_key,
        file_name.as_deref(),
        &content_type,
    );

    let attachment = Attachment {
        content_type,
        file_path: if file_path.exists() {
            Some(file_path.to_string_lossy().to_string())
        } else {
            None
        },
        file_name,
        width,
        height,
        size,
    };

    (attachment, cache_key)
}

/// Spawn a background tokio task to download an attachment and notify the listener.
fn spawn_background_download(
    runtime_handle: &tokio::runtime::Handle,
    manager: PresageManager,
    pointer: AttachmentPointer,
    attachments_dir: PathBuf,
    channel_id: String,
    message_id: String,
    attachment_index: u32,
    listener: Arc<dyn MessageListener>,
    inflight: Arc<RwLock<HashSet<String>>>,
    cache_key: String,
) {
    // Check and insert into inflight set atomically
    {
        let mut set = inflight.write();
        if set.contains(&cache_key) {
            return; // Already downloading
        }
        set.insert(cache_key.clone());
    }

    runtime_handle.spawn(async move {
        // Re-check cache (another task may have completed)
        let content_type = pointer
            .content_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let file_path = cached_attachment_path(
            &attachments_dir,
            &cache_key,
            pointer.file_name.as_deref(),
            &content_type,
        );

        let attachment = if file_path.exists() {
            Attachment {
                content_type,
                file_path: Some(file_path.to_string_lossy().to_string()),
                file_name: pointer.file_name.clone(),
                width: pointer.width,
                height: pointer.height,
                size: pointer.size,
            }
        } else {
            download_and_save_attachment(&manager, &pointer, &attachments_dir).await
        };

        // Remove from inflight set
        {
            let mut set = inflight.write();
            set.remove(&cache_key);
        }

        // Notify listener
        listener.on_attachment_downloaded(
            channel_id,
            message_id,
            attachment_index,
            attachment,
        );
    });
}

/// Result of processing a Content message
enum ProcessedContent {
    /// A regular user-visible message (with attachment pointers to download,
    /// raw mentions as (start, length, uuid) tuples,
    /// link previews with their optional image pointers,
    /// and raw quote data as (id, author_aci, text) tuple)
    Message(
        Message,
        Vec<AttachmentPointer>,
        Vec<(u32, u32, String)>,
        Vec<(LinkPreview, Option<AttachmentPointer>)>,
        Option<RawQuote>,
    ),
    /// An edit of an existing message. The inner `Message` carries the NEW content
    /// keyed under the ORIGINAL (target) timestamp and has `edited = true`. The
    /// trailing `u64` is the edit's own envelope timestamp — the stale duplicate
    /// row presage inserted, which we delete from the store.
    Edit(
        Message,
        Vec<AttachmentPointer>,
        Vec<(u32, u32, String)>,
        Vec<(LinkPreview, Option<AttachmentPointer>)>,
        Option<RawQuote>,
        u64,
    ),
    /// A reaction on an existing message
    Reaction(ReactionEvent),
    /// A read receipt from a contact (timestamps of our messages they read)
    ReadReceipt { sender_id: String, timestamps: Vec<u64> },
    /// A read sync from one of our own linked devices (e.g. we read the thread
    /// on our phone). Each entry is (sender_aci, timestamp) identifying an
    /// incoming message that has now been read elsewhere.
    ReadSync { entries: Vec<(String, u64)> },
    /// A typing indicator (started or stopped).
    /// `group_id` is the raw bytes from the typing message (group identifier, not master key).
    /// For DMs it is None.
    Typing { group_id: Option<Vec<u8>>, sender_id: String, started: bool },
    /// A call answer (indicates a call with the given offer id was answered)
    CallAnswer { call_id: u64 },
}

/// Resolve a `Thread` from a channel_id string (64-hex group master key, or a
/// contact UUID). Returns None if the id is malformed.
fn thread_from_channel_id(channel_id: &str) -> Option<Thread> {
    if channel_id.len() == 64 {
        let key_bytes = hex::decode(channel_id).ok()?;
        let key: [u8; 32] = key_bytes.try_into().ok()?;
        Some(Thread::Group(key))
    } else {
        let uuid: Uuid = channel_id.parse().ok()?;
        Some(Thread::Contact(ServiceId::from(Aci::from(uuid))))
    }
}

/// Resolve which channel a synced read refers to. A `SyncMessage.Read` entry
/// identifies a message by its sender ACI and timestamp, never by thread, so we
/// have to find the message: it is either in the DM thread with that sender, or
/// in one of our groups (where the ACI is the individual sender, not the group).
async fn channel_for_synced_read(
    manager: &PresageManager,
    sender_aci: &str,
    timestamp: u64,
    group_channel_ids: &[String],
) -> Option<String> {
    let store = manager.store();

    if let Ok(uuid) = sender_aci.parse::<Uuid>() {
        let dm_thread = Thread::Contact(ServiceId::from(Aci::from(uuid)));
        if matches!(store.message(&dm_thread, timestamp).await, Ok(Some(_))) {
            return Some(uuid.to_string());
        }
    }

    for channel_id in group_channel_ids {
        if let Some(thread) = thread_from_channel_id(channel_id) {
            if matches!(store.message(&thread, timestamp).await, Ok(Some(_))) {
                return Some(channel_id.clone());
            }
        }
    }

    None
}

/// Count incoming messages in `channel_id` newer than `last_read_ts`. Mirrors
/// the unread accounting `get_channels` does on startup so a read sync and a
/// cold start agree on the badge.
async fn count_unread_since(
    manager: &PresageManager,
    channel_id: &str,
    last_read_ts: u64,
    my_user_id: Uuid,
) -> u32 {
    let thread = match thread_from_channel_id(channel_id) {
        Some(t) => t,
        None => return 0,
    };
    let messages = match manager.store().messages(&thread, ..).await {
        Ok(m) => m,
        Err(_) => return 0,
    };

    // messages() is ordered newest-first, so we can stop at the read boundary.
    const MAX_SCAN: u32 = 500;
    let mut unread = 0u32;
    let mut scanned = 0u32;
    for result in messages {
        let content = match result {
            Ok(c) => c,
            Err(_) => continue,
        };
        let ts = content.metadata.timestamp;
        if ts <= last_read_ts {
            break;
        }
        if is_protocol_noise(&content.body) {
            continue;
        }
        scanned += 1;
        if content.metadata.sender.raw_uuid() != my_user_id {
            unread += 1;
        }
        if scanned >= MAX_SCAN {
            break;
        }
    }
    unread
}

/// True for content that never shows up as a standalone row in the message list
/// (reactions, profile-key/expiration-timer updates and friends).
fn is_protocol_noise(body: &ContentBody) -> bool {
    let dm = match body {
        ContentBody::DataMessage(dm) => Some(dm),
        ContentBody::SynchronizeMessage(sync) => {
            sync.sent.as_ref().and_then(|sent| sent.message.as_ref())
        }
        _ => None,
    };
    match dm {
        Some(dm) => {
            dm.reaction.is_some()
                || (dm.flags.unwrap_or(0) != 0 && dm.body.is_none() && dm.attachments.is_empty())
        }
        None => false,
    }
}

/// Extract channel_id from a DataMessage (group context or sender UUID)
fn channel_id_from_dm(dm: &DataMessage, fallback_uuid: Uuid) -> Option<String> {
    if let Some(group_v2) = &dm.group_v2 {
        group_v2.master_key.as_ref().map(hex::encode)
    } else {
        Some(fallback_uuid.to_string())
    }
}

/// Spawn a background tokio task to download a link preview image and notify the listener.
fn spawn_preview_image_download(
    runtime_handle: &tokio::runtime::Handle,
    manager: PresageManager,
    pointer: AttachmentPointer,
    attachments_dir: PathBuf,
    channel_id: String,
    message_id: String,
    preview_index: u32,
    listener: Arc<dyn MessageListener>,
    inflight: Arc<RwLock<HashSet<String>>>,
    cache_key: String,
) {
    // Check and insert into inflight set atomically
    {
        let mut set = inflight.write();
        if set.contains(&cache_key) {
            return; // Already downloading
        }
        set.insert(cache_key.clone());
    }

    runtime_handle.spawn(async move {
        // Re-check cache (another task may have completed)
        let content_type = pointer
            .content_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let file_path = cached_attachment_path(
            &attachments_dir,
            &cache_key,
            pointer.file_name.as_deref(),
            &content_type,
        );

        let attachment = if file_path.exists() {
            Attachment {
                content_type,
                file_path: Some(file_path.to_string_lossy().to_string()),
                file_name: pointer.file_name.clone(),
                width: pointer.width,
                height: pointer.height,
                size: pointer.size,
            }
        } else {
            download_and_save_attachment(&manager, &pointer, &attachments_dir).await
        };

        // Remove from inflight set
        {
            let mut set = inflight.write();
            set.remove(&cache_key);
        }

        // Notify listener
        listener.on_link_preview_image_downloaded(
            channel_id,
            message_id,
            preview_index,
            attachment,
        );
    });
}

/// Extract link previews from a DataMessage.
/// Returns a list of (LinkPreview, Option<AttachmentPointer>) tuples.
fn extract_previews(dm: &DataMessage) -> Vec<(LinkPreview, Option<AttachmentPointer>)> {
    dm.preview
        .iter()
        .map(|p| {
            let lp = LinkPreview {
                url: p.url.clone().unwrap_or_default(),
                title: p.title.clone(),
                description: p.description.clone(),
                image: None, // filled after download
                date: p.date,
            };
            (lp, p.image.clone())
        })
        .collect()
}

/// Extract mention data from body_ranges.
/// Returns a list of (start, length, uuid_string) tuples for mention ranges.
fn extract_mentions(body_ranges: &[presage::proto::BodyRange]) -> Vec<(u32, u32, String)> {
    use presage::proto::body_range::AssociatedValue;
    let mut mentions = Vec::new();
    for range in body_ranges {
        let start = range.start.unwrap_or(0);
        let length = range.length.unwrap_or(1);
        if let Some(ref av) = range.associated_value {
            let uuid_str = match av {
                AssociatedValue::MentionAci(s) => Some(s.clone()),
                AssociatedValue::MentionAciBinary(bytes) => {
                    Uuid::from_slice(bytes).ok().map(|u| u.to_string())
                }
                _ => None,
            };
            if let Some(uuid) = uuid_str {
                mentions.push((start, length, uuid));
            }
        }
    }
    mentions
}

/// Raw quote data: (id, author_aci, text, mentions in the text)
type RawQuote = (u64, String, Option<String>, Vec<(u32, u32, String)>);

/// Extract raw quote data from a DataMessage.
fn extract_raw_quote(dm: &DataMessage) -> Option<RawQuote> {
    let q = dm.quote.as_ref()?;
    let id = q.id?;
    // Try string ACI first, then binary
    let author_aci = if let Some(ref aci) = q.author_aci {
        aci.clone()
    } else if let Some(ref bytes) = q.author_aci_binary {
        Uuid::from_slice(bytes).ok()?.to_string()
    } else {
        return None;
    };
    Some((id, author_aci, q.text.clone(), extract_mentions(&q.body_ranges)))
}

/// Resolve raw mention tuples into Mention structs by looking up display names.
///
/// A mention carries only the person's ACI; like the official clients, each
/// reader sees the name *they* know that person by.
async fn resolve_mentions(
    raw: &[(u32, u32, String)],
    manager: &PresageManager,
) -> Vec<Mention> {
    let mut resolved = Vec::with_capacity(raw.len());
    for (start, length, uuid_str) in raw {
        let mut name = String::new();
        if let Ok(uuid) = uuid_str.parse::<Uuid>() {
            let sid = ServiceId::from(Aci::from(uuid));
            name = resolve_contact_name_readonly(manager, uuid, &sid).await.0;
            if name.is_empty() && uuid == manager.registration_data().service_ids.aci {
                let key = manager.registration_data().profile_key();
                name = stored_profile_name(manager, uuid, key).await;
            }
        }
        if name.is_empty() {
            name = "Unknown".to_string();
        }
        resolved.push(Mention {
            start: *start,
            length: *length,
            uuid: uuid_str.clone(),
            name,
        });
    }
    resolved
}

/// Turn text as sent over the wire into display text: each mention's
/// placeholder becomes "@Name", and the returned mentions locate those names.
async fn resolve_body(
    text: Option<&str>,
    raw_mentions: &[(u32, u32, String)],
    manager: &PresageManager,
) -> (Option<String>, Vec<Mention>) {
    let Some(text) = text else {
        return (None, vec![]);
    };
    if raw_mentions.is_empty() {
        return (Some(text.to_string()), vec![]);
    }
    let mut mentions = resolve_mentions(raw_mentions, manager).await;
    let body = replace_mention_placeholders(text, &mut mentions);
    (Some(body), mentions)
}

/// Name from an already-downloaded profile, or empty.
async fn stored_profile_name(manager: &PresageManager, uuid: Uuid, key: ProfileKey) -> String {
    match manager.store().profile(uuid, key).await {
        Ok(Some(profile)) => profile.name.map(|n| n.to_string()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Replace the U+FFFC placeholder of each mention in body text with "@Name",
/// moving the mentions to where the names ended up. Offsets are in UTF-16 code
/// units, both on the wire and in JavaScript. Mentions that are out of bounds
/// or overlap an earlier one are dropped.
fn replace_mention_placeholders(body: &str, mentions: &mut Vec<Mention>) -> String {
    let units: Vec<u16> = body.encode_utf16().collect();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut cursor = 0;
    mentions.sort_by_key(|m| m.start);
    mentions.retain_mut(|mention| {
        let start = mention.start as usize;
        let end = start.saturating_add(mention.length as usize);
        if start < cursor || end > units.len() || start == end {
            return false;
        }
        out.extend_from_slice(&units[cursor..start]);
        mention.start = out.len() as u32;
        out.push(b'@' as u16);
        out.extend(mention.name.encode_utf16());
        mention.length = out.len() as u32 - mention.start;
        cursor = end;
        true
    });
    out.extend_from_slice(&units[cursor..]);
    String::from_utf16_lossy(&out)
}

/// The inverse of `replace_mention_placeholders`, for sending: collapse each
/// "@Name" to a U+FFFC placeholder and describe who it stands for in a body
/// range. The name itself is never sent, since it may be a private one from
/// the user's own contacts.
fn encode_mentions(text: &str, mentions: &[Mention]) -> (String, Vec<presage::proto::BodyRange>) {
    use presage::proto::body_range::AssociatedValue;
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut sorted: Vec<&Mention> = mentions.iter().collect();
    sorted.sort_by_key(|m| m.start);

    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut ranges = Vec::new();
    let mut cursor = 0;
    for mention in sorted {
        let start = mention.start as usize;
        let end = start.saturating_add(mention.length as usize);
        let Ok(uuid) = mention.uuid.parse::<Uuid>() else {
            continue;
        };
        if start < cursor || end > units.len() || start == end {
            continue;
        }
        out.extend_from_slice(&units[cursor..start]);
        ranges.push(presage::proto::BodyRange {
            start: Some(out.len() as u32),
            length: Some(1),
            // Official clients send only the binary form now
            associated_value: Some(AssociatedValue::MentionAciBinary(uuid.as_bytes().to_vec())),
        });
        out.push(0xFFFC);
        cursor = end;
    }
    out.extend_from_slice(&units[cursor..]);
    (String::from_utf16_lossy(&out), ranges)
}

fn encode_optional_mentions(
    text: Option<&str>,
    mentions: &[Mention],
) -> (Option<String>, Vec<presage::proto::BodyRange>) {
    match text {
        Some(text) => {
            let (body, ranges) = encode_mentions(text, mentions);
            (Some(body), ranges)
        }
        None => (None, vec![]),
    }
}

/// Clients too old to understand mentions are told so by this version.
fn mentions_protocol_version(ranges: &[presage::proto::BodyRange]) -> Option<u32> {
    use presage::proto::data_message::ProtocolVersion;
    (!ranges.is_empty()).then_some(ProtocolVersion::Mentions as u32)
}

/// Build a `ProcessedContent::Edit` from an edit's new `DataMessage`.
///
/// The resulting `Message` is keyed under `target_ts` (the original message's
/// timestamp) and flagged `edited`, so the client replaces the original in place.
/// `edit_ts` is the edit's own envelope timestamp — the stale duplicate row that
/// presage inserted, which the receive loop deletes from the store.
fn build_edit_message(
    data_message: &DataMessage,
    target_ts: u64,
    edit_ts: u64,
    channel_id: String,
    sender_id: String,
    is_outgoing: bool,
) -> Option<ProcessedContent> {
    let body = data_message.body.clone();
    let pointers = data_message.attachments.clone();
    let raw_mentions = extract_mentions(&data_message.body_ranges);
    let raw_previews = extract_previews(data_message);
    let raw_quote = extract_raw_quote(data_message);

    Some(ProcessedContent::Edit(
        Message {
            id: target_ts.to_string(),
            channel_id,
            sender_id,
            sender_name: None,
            body,
            timestamp: target_ts,
            is_outgoing,
            status: if is_outgoing {
                MessageStatus::Sent
            } else {
                MessageStatus::Delivered
            },
            attachments: vec![],
            reactions: vec![],
            mentions: vec![],
            read_by: vec![],
            previews: vec![],
            quote: None,
            message_type: MessageType::Regular,
            edited: true,
            expire_timer: data_message.expire_timer.unwrap_or(0),
        },
        pointers,
        raw_mentions,
        raw_previews,
        raw_quote,
        edit_ts,
    ))
}

/// A "set disappearing messages to …" notice. `seconds` is the new timer.
fn timer_update_message(
    timestamp: u64,
    channel_id: String,
    sender_id: String,
    is_outgoing: bool,
    seconds: u32,
) -> Message {
    Message {
        id: timestamp.to_string(),
        channel_id,
        sender_id,
        sender_name: None,
        body: None,
        timestamp,
        is_outgoing,
        status: if is_outgoing {
            MessageStatus::Sent
        } else {
            MessageStatus::Delivered
        },
        attachments: vec![],
        reactions: vec![],
        mentions: vec![],
        read_by: vec![],
        previews: vec![],
        quote: None,
        message_type: MessageType::TimerUpdate,
        edited: false,
        expire_timer: seconds,
    }
}

/// Process incoming content and convert to our Message type or a reaction event.
/// `fallback_channel_id` is used when the content doesn't carry a destination
/// (e.g. stored SynchronizeMessage blobs that lack destination_service_id).
fn process_content(
    content: &Content,
    my_user_id: Uuid,
    fallback_channel_id: Option<&str>,
) -> Option<ProcessedContent> {
    let sender_service_id = content.metadata.sender;
    let sender_uuid = sender_service_id.raw_uuid();
    let timestamp = content.metadata.timestamp;
    let is_outgoing = sender_uuid == my_user_id;

    match &content.body {
        ContentBody::DataMessage(dm) => {
            // Check if this is a reaction
            if let Some(reaction) = &dm.reaction {
                if let Some(emoji) = &reaction.emoji {
                    let channel_id = channel_id_from_dm(dm, sender_uuid)?;
                    return Some(ProcessedContent::Reaction(ReactionEvent {
                        channel_id,
                        emoji: emoji.clone(),
                        sender_id: sender_uuid.to_string(),
                        target_timestamp: reaction.target_sent_timestamp.unwrap_or(0),
                        remove: reaction.remove.unwrap_or(false),
                    }));
                }
            }

            // A disappearing-messages timer change shows as a notice in the chat
            if expiry::is_timer_update(dm) && dm.body.is_none() && dm.attachments.is_empty() {
                let channel_id = channel_id_from_dm(dm, sender_uuid)?;
                return Some(ProcessedContent::Message(
                    timer_update_message(
                        timestamp,
                        channel_id,
                        sender_uuid.to_string(),
                        is_outgoing,
                        dm.expire_timer.unwrap_or(0),
                    ),
                    vec![],
                    vec![],
                    vec![],
                    None,
                ));
            }

            // Skip protocol-level messages that aren't user-visible
            // (profile key updates, end-session)
            let flags = dm.flags.unwrap_or(0);
            if flags != 0 && dm.body.is_none() && dm.attachments.is_empty() {
                return None;
            }

            let body = dm.body.clone();
            let pointers = dm.attachments.clone();
            let channel_id = channel_id_from_dm(dm, sender_uuid)?;
            let raw_mentions = extract_mentions(&dm.body_ranges);
            let raw_previews = extract_previews(dm);
            let raw_quote = extract_raw_quote(dm);

            Some(ProcessedContent::Message(
                Message {
                    id: timestamp.to_string(),
                    channel_id,
                    sender_id: sender_uuid.to_string(),
                    sender_name: None,
                    body,
                    timestamp,
                    is_outgoing,
                    status: MessageStatus::Delivered,
                    attachments: vec![],
                    reactions: vec![],
                    mentions: vec![],
                    read_by: vec![],
                    previews: vec![],
                    quote: None,
                    message_type: MessageType::Regular,
                    edited: false,
                    expire_timer: dm.expire_timer.unwrap_or(0),
                },
                pointers,
                raw_mentions,
                raw_previews,
                raw_quote,
            ))
        }
        ContentBody::SynchronizeMessage(sync) => {
            // A read sync from one of our own devices: we read these messages
            // somewhere else (phone, iPad, Desktop) and should clear the unread
            // badge here too. Newer clients send the ACI as 16 raw bytes in
            // `sender_aci_binary`; older ones send the hyphenated string.
            if !sync.read.is_empty() {
                let entries: Vec<(String, u64)> = sync
                    .read
                    .iter()
                    .filter_map(|r| {
                        let ts = r.timestamp?;
                        let aci = read_sync_sender_aci(&r.sender_aci, &r.sender_aci_binary)?;
                        Some((aci, ts))
                    })
                    .collect();
                if !entries.is_empty() {
                    info!("Received read sync from own device for {} messages", entries.len());
                    return Some(ProcessedContent::ReadSync { entries });
                }
            }

            if let Some(sent) = &sync.sent {
                // An edit we made from another device (sync'd to us)
                if let Some(EditMessage {
                    target_sent_timestamp: Some(target_ts),
                    data_message: Some(dm),
                }) = &sent.edit_message
                {
                    let channel_id = if let Some(group_v2) = &dm.group_v2 {
                        group_v2.master_key.as_ref().map(hex::encode)?
                    } else if let Some(dest) = &sent.destination_service_id {
                        dest.clone()
                    } else if let Some(fallback) = fallback_channel_id {
                        fallback.to_string()
                    } else {
                        return None;
                    };
                    return build_edit_message(
                        dm,
                        *target_ts,
                        timestamp,
                        channel_id,
                        my_user_id.to_string(),
                        true,
                    );
                }
                if let Some(dm) = &sent.message {
                    // Check if this is a reaction we sent from another device
                    if let Some(reaction) = &dm.reaction {
                        if let Some(emoji) = &reaction.emoji {
                            let channel_id = if let Some(group_v2) = &dm.group_v2 {
                                group_v2.master_key.as_ref().map(hex::encode)?
                            } else if let Some(dest) = &sent.destination_service_id {
                                dest.clone()
                            } else if let Some(fallback) = fallback_channel_id {
                                fallback.to_string()
                            } else {
                                return None;
                            };
                            return Some(ProcessedContent::Reaction(ReactionEvent {
                                channel_id,
                                emoji: emoji.clone(),
                                sender_id: my_user_id.to_string(),
                                target_timestamp: reaction.target_sent_timestamp.unwrap_or(0),
                                remove: reaction.remove.unwrap_or(false),
                            }));
                        }
                    }

                    let channel_id = if let Some(group_v2) = &dm.group_v2 {
                        group_v2.master_key.as_ref().map(hex::encode)?
                    } else if let Some(dest) = &sent.destination_service_id {
                        dest.clone()
                    } else if let Some(fallback) = fallback_channel_id {
                        fallback.to_string()
                    } else {
                        return None;
                    };

                    // A timer change we made on another device
                    if expiry::is_timer_update(dm) && dm.body.is_none() && dm.attachments.is_empty() {
                        return Some(ProcessedContent::Message(
                            timer_update_message(
                                timestamp,
                                channel_id,
                                my_user_id.to_string(),
                                true,
                                dm.expire_timer.unwrap_or(0),
                            ),
                            vec![],
                            vec![],
                            vec![],
                            None,
                        ));
                    }

                    let flags = dm.flags.unwrap_or(0);
                    if flags != 0 && dm.body.is_none() && dm.attachments.is_empty() {
                        return None;
                    }

                    let body = dm.body.clone();
                    let pointers = dm.attachments.clone();
                    let raw_mentions = extract_mentions(&dm.body_ranges);
                    let raw_previews = extract_previews(dm);
                    let raw_quote = extract_raw_quote(dm);

                    return Some(ProcessedContent::Message(
                        Message {
                            id: timestamp.to_string(),
                            channel_id,
                            sender_id: my_user_id.to_string(),
                            sender_name: None,
                            body,
                            timestamp,
                            is_outgoing: true,
                            status: MessageStatus::Sent,
                            attachments: vec![],
                            reactions: vec![],
                            mentions: vec![],
                            read_by: vec![],
                            previews: vec![],
                            quote: None,
                            message_type: MessageType::Regular,
                            edited: false,
                            expire_timer: dm.expire_timer.unwrap_or(0),
                        },
                        pointers,
                        raw_mentions,
                        raw_previews,
                        raw_quote,
                    ));
                }
            }
            None
        }
        ContentBody::ReceiptMessage(receipt) => {
            let is_read = receipt.r#type == Some(receipt_message::Type::Read as i32);
            if is_read && !receipt.timestamp.is_empty() {
                info!("Received read receipt from {} for {} timestamps", sender_uuid, receipt.timestamp.len());
                Some(ProcessedContent::ReadReceipt {
                    sender_id: sender_uuid.to_string(),
                    timestamps: receipt.timestamp.clone(),
                })
            } else {
                None
            }
        }
        ContentBody::TypingMessage(typing) => {
            let started = typing.action == Some(typing_message::Action::Started as i32);
            Some(ProcessedContent::Typing {
                group_id: typing.group_id.clone(),
                sender_id: sender_uuid.to_string(),
                started,
            })
        }
        ContentBody::CallMessage(call) => {
            if let Some(offer) = &call.offer {
                let is_video = offer.r#type == Some(call_message::offer::Type::OfferVideoCall as i32);
                let channel_id = fallback_channel_id
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| sender_uuid.to_string());
                // Outgoing offers are calls we placed; incoming default to missed
                // (will be upgraded to answered if a CallAnswer is found during post-processing)
                let message_type = if is_outgoing {
                    if is_video { MessageType::VideoCall } else { MessageType::AudioCall }
                } else if is_video {
                    MessageType::MissedVideoCall
                } else {
                    MessageType::MissedAudioCall
                };
                Some(ProcessedContent::Message(
                    Message {
                        id: timestamp.to_string(),
                        channel_id,
                        sender_id: sender_uuid.to_string(),
                        sender_name: None,
                        body: None,
                        timestamp,
                        is_outgoing,
                        status: MessageStatus::Delivered,
                        attachments: vec![],
                        reactions: vec![],
                        mentions: vec![],
                        read_by: vec![],
                        previews: vec![],
                        quote: None,
                        message_type,
                        edited: false,
                        expire_timer: 0,
                    },
                    vec![],
                    vec![],
                    vec![],
                    None,
                ))
            } else if let Some(answer) = &call.answer {
                // Answer means the call was picked up — used to upgrade missed → answered
                if let Some(call_id) = answer.id {
                    Some(ProcessedContent::CallAnswer { call_id })
                } else {
                    None
                }
            } else {
                None
            }
        }
        ContentBody::EditMessage(EditMessage {
            target_sent_timestamp: Some(target_ts),
            data_message: Some(dm),
        }) => {
            let channel_id = channel_id_from_dm(dm, sender_uuid)?;
            build_edit_message(
                dm,
                *target_ts,
                timestamp,
                channel_id,
                sender_uuid.to_string(),
                is_outgoing,
            )
        }
        _ => None,
    }
}

/// Resolve a contact's display name with fallback chain:
/// 1. Contact name from contacts table
/// 2. Cached profile name (given_name + family_name) from profiles table
/// 3. Fetch profile from Signal servers (requires &mut manager) and cache it
/// 4. UUID string as final fallback
///
/// Also returns phone number if available from the contact record.
async fn resolve_contact_name(
    manager: &mut PresageManager,
    uuid: Uuid,
    service_id: &ServiceId,
) -> (String, Option<String>) {
    let mut phone_number: Option<String> = None;

    // Try contact name first; also extract profile key and phone from the record
    let contact_profile_key = if let Ok(Some(contact)) =
        manager.store().contact_by_id(service_id).await
    {
        phone_number = contact.phone_number.as_ref().map(|p| p.to_string());
        if !contact.name.is_empty() {
            return (contact.name.clone(), phone_number);
        }
        <Vec<u8> as TryInto<[u8; 32]>>::try_into(contact.profile_key.clone())
            .ok()
            .map(ProfileKey::create)
    } else {
        None
    };

    // Resolve the profile key: prefer store, fall back to contact record
    let profile_key = match manager.store().profile_key(service_id).await {
        Ok(Some(pk)) => Some(pk),
        _ => contact_profile_key,
    };

    if let Some(profile_key) = profile_key {
        // Check local cache first
        if let Ok(Some(profile)) = manager.store().profile(uuid, profile_key).await {
            if let Some(profile_name) = &profile.name {
                let name = profile_name.to_string();
                if !name.is_empty() {
                    return (name, phone_number);
                }
            }
        }

        // Not cached — fetch from Signal servers (also saves to store)
        match manager.retrieve_profile_by_uuid(uuid, profile_key).await {
            Ok(profile) => {
                if let Some(profile_name) = &profile.name {
                    let name = profile_name.to_string();
                    if !name.is_empty() {
                        return (name, phone_number);
                    }
                }
            }
            Err(e) => {
                warn!("resolve_contact_name({}): network fetch failed: {}", uuid, e);
            }
        }
    }

    // Profile key missing or produced no name — scan stored messages for an
    // incoming DataMessage with the contact's real profile key, and also
    // extract phone number from outgoing SyncMessage destination_e164.
    let thread = Thread::Contact(*service_id);
    let mut found_pk = None;
    if let Ok(messages) = manager.store().messages(&thread, ..).await {
        let mut count = 0;
        for msg in messages.flatten() {
            count += 1;
            match &msg.body {
                ContentBody::DataMessage(dm) => {
                    // Only use profile key from messages actually sent BY this contact
                    if msg.metadata.sender == *service_id {
                        if let Some(ref pk_bytes) = dm.profile_key {
                            if let Ok(key_bytes) = <Vec<u8> as TryInto<[u8; 32]>>::try_into(pk_bytes.clone()) {
                                found_pk = Some(ProfileKey::create(key_bytes));
                                break;
                            }
                        }
                    }
                }
                ContentBody::SynchronizeMessage(sm) => {
                    // Extract phone number from outgoing message destination
                    if phone_number.is_none() {
                        if let Some(e164) = sm.sent.as_ref().and_then(|s| s.destination_e164.clone()) {
                            if !e164.is_empty() {
                                phone_number = Some(e164);
                            }
                        }
                    }
                }
                _ => {}
            }
            if count >= 50 { break; }
        }
    }
    if let Some(pk) = found_pk {
        match manager.retrieve_profile_by_uuid(uuid, pk).await {
            Ok(profile) => {
                if let Some(profile_name) = &profile.name {
                    let name = profile_name.to_string();
                    if !name.is_empty() {
                        return (name, phone_number);
                    }
                }
            }
            Err(e) => {
                warn!("resolve_contact_name({}): network fetch with msg key failed: {}", uuid, e);
            }
        }
    }

    // Final fallback: empty string (never return the UUID as a name)
    (String::new(), phone_number)
}

/// Read-only variant that only checks local store (no network fetch).
/// Used in the receive loop where we only have a shared reference.
async fn resolve_contact_name_readonly(
    manager: &PresageManager,
    uuid: Uuid,
    service_id: &ServiceId,
) -> (String, Option<String>) {
    let mut phone_number: Option<String> = None;

    // Try contact name first; also extract profile key and phone from the record
    let contact_profile_key = if let Ok(Some(contact)) =
        manager.store().contact_by_id(service_id).await
    {
        phone_number = contact.phone_number.as_ref().map(|p| p.to_string());
        if !contact.name.is_empty() {
            return (contact.name.clone(), phone_number);
        }
        <Vec<u8> as TryInto<[u8; 32]>>::try_into(contact.profile_key.clone())
            .ok()
            .map(ProfileKey::create)
    } else {
        None
    };

    // Resolve the profile key: prefer store, fall back to contact record
    let profile_key = match manager.store().profile_key(service_id).await {
        Ok(Some(pk)) => Some(pk),
        _ => contact_profile_key,
    };

    if let Some(profile_key) = profile_key {
        if let Ok(Some(profile)) = manager.store().profile(uuid, profile_key).await {
            if let Some(profile_name) = &profile.name {
                let name = profile_name.to_string();
                if !name.is_empty() {
                    return (name, phone_number);
                }
            }
        }
    }

    // Final fallback: empty string (never return the UUID as a name)
    (String::new(), phone_number)
}

/// Extract the sender ACI from a `SyncMessage.Read` entry as a hyphenated UUID
/// string. Signal clients populate either the legacy string field or the newer
/// 16-byte binary field, so accept whichever is present.
fn read_sync_sender_aci(
    sender_aci: &Option<String>,
    sender_aci_binary: &Option<Vec<u8>>,
) -> Option<String> {
    if let Some(bytes) = sender_aci_binary {
        if let Ok(uuid) = Uuid::from_slice(bytes) {
            return Some(uuid.to_string());
        }
    }
    sender_aci
        .as_ref()
        .and_then(|s| s.parse::<Uuid>().ok())
        .map(|u| u.to_string())
}

/// Load read state from disk, returning empty map on any error.
fn load_read_state(data_dir: &std::path::Path) -> HashMap<String, u64> {
    let path = data_dir.join("read_state.json");
    match std::fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Persist read state to disk. Best-effort; errors are logged.
fn save_read_state(data_dir: &std::path::Path, state: &HashMap<String, u64>) {
    let path = data_dir.join("read_state.json");
    match serde_json::to_string(state) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                warn!("Failed to write read_state.json: {}", e);
            }
        }
        Err(e) => {
            warn!("Failed to serialize read state: {}", e);
        }
    }
}

/// Load persisted read receipts from disk (timestamp → list of reader UUIDs).
fn load_read_receipts(data_dir: &std::path::Path) -> HashMap<u64, Vec<String>> {
    let path = data_dir.join("read_receipts.json");
    match std::fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Persist read receipts to disk. Best-effort; errors are logged.
fn save_read_receipts(data_dir: &std::path::Path, receipts: &HashMap<u64, Vec<String>>) {
    let path = data_dir.join("read_receipts.json");
    match serde_json::to_string(receipts) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                warn!("Failed to write read_receipts.json: {}", e);
            }
        }
        Err(e) => {
            warn!("Failed to serialize read receipts: {}", e);
        }
    }
}

/// Load the set of edited message timestamps from disk.
fn load_edited_messages(data_dir: &std::path::Path) -> HashSet<u64> {
    let path = data_dir.join("edited_messages.json");
    match std::fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
        Err(_) => HashSet::new(),
    }
}

/// Persist the set of edited message timestamps to disk. Best-effort.
fn save_edited_messages(data_dir: &std::path::Path, edited: &HashSet<u64>) {
    let path = data_dir.join("edited_messages.json");
    match serde_json::to_string(edited) {
        Ok(json) => {
            if let Err(e) = std::fs::write(&path, json) {
                warn!("Failed to write edited_messages.json: {}", e);
            }
        }
        Err(e) => {
            warn!("Failed to serialize edited messages: {}", e);
        }
    }
}

/// Generate a preview string for attachment-only messages (e.g. "📷 Photo")
fn attachment_preview_text(attachments: &[AttachmentPointer]) -> Option<String> {
    if attachments.is_empty() {
        return None;
    }
    let first_type = attachments[0]
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    let label = if first_type.starts_with("image/") {
        "📷 Photo"
    } else if first_type.starts_with("video/") {
        "🎥 Video"
    } else if first_type.starts_with("audio/") {
        "🎵 Audio"
    } else {
        "📎 File"
    };
    if attachments.len() > 1 {
        Some(format!("{} (+{})", label, attachments.len() - 1))
    } else {
        Some(label.to_string())
    }
}

/// Determine file extension from a MIME content type
fn extension_from_content_type(content_type: &str) -> String {
    // Content types can carry parameters ("text/plain; charset=utf-8") and
    // arbitrary casing, so normalize before matching.
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let known = match base.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/3gpp" => "3gp",
        "audio/aac" => "aac",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }

    // Fall back to the system MIME database before settling for ".bin".
    mime_guess::get_mime_extensions_str(&base)
        .and_then(|exts| exts.first())
        .map(|ext| (*ext).to_string())
        .unwrap_or_else(|| "bin".to_string())
}

/// Pick the on-disk extension for a cached attachment.
///
/// The sender-provided filename is the most reliable source: Signal often sends
/// documents as `application/octet-stream`, which would otherwise land on
/// ".bin" and leave QuickLook unable to preview the file. Fall back to the
/// content type when there is no usable extension on the name.
fn attachment_extension(file_name: Option<&str>, content_type: &str) -> String {
    if let Some(name) = file_name {
        if let Some(ext) = std::path::Path::new(name).extension() {
            let ext = ext.to_string_lossy().to_ascii_lowercase();
            if !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return ext;
            }
        }
    }
    extension_from_content_type(content_type)
}

/// Resolve where a cached attachment lives on disk.
///
/// Prefers the extension derived from the sender's filename, but reuses a file
/// already cached under an older naming scheme so improving the extension logic
/// does not force every previously downloaded attachment to be fetched again.
fn cached_attachment_path(
    attachments_dir: &std::path::Path,
    cache_key: &str,
    file_name: Option<&str>,
    content_type: &str,
) -> PathBuf {
    let preferred = attachments_dir.join(format!(
        "{}.{}",
        cache_key,
        attachment_extension(file_name, content_type)
    ));
    if preferred.exists() {
        return preferred;
    }

    for legacy_ext in [extension_from_content_type(content_type), "bin".to_string()] {
        let legacy = attachments_dir.join(format!("{}.{}", cache_key, legacy_ext));
        if legacy.exists() {
            return legacy;
        }
    }

    preferred
}

/// Download an attachment from Signal CDN, cache it to disk, and return metadata.
async fn download_and_save_attachment(
    manager: &PresageManager,
    pointer: &AttachmentPointer,
    attachments_dir: &std::path::Path,
) -> Attachment {
    let content_type = pointer
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let file_name = pointer.file_name.clone();
    let width = pointer.width;
    let height = pointer.height;
    let size = pointer.size;

    // Build a unique cache key from digest or CDN identifier
    let cache_key = if let Some(digest) = &pointer.digest {
        hex::encode(digest)
    } else {
        match &pointer.attachment_identifier {
            Some(AttachmentIdentifier::CdnId(id)) => format!("cdn_{}", id),
            Some(AttachmentIdentifier::CdnKey(key)) => {
                format!("key_{}", key.replace('/', "_"))
            }
            None => format!(
                "unknown_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            ),
        }
    };

    let file_path = cached_attachment_path(
        attachments_dir,
        &cache_key,
        file_name.as_deref(),
        &content_type,
    );

    // Return cached file if it exists
    if file_path.exists() {
        return Attachment {
            content_type,
            file_path: Some(file_path.to_string_lossy().to_string()),
            file_name,
            width,
            height,
            size,
        };
    }

    // Download and decrypt from Signal CDN
    match manager.get_attachment(pointer).await {
        Ok(data) => {
            if std::fs::write(&file_path, &data).is_ok() {
                info!(
                    "Saved attachment {} ({} bytes)",
                    file_path.display(),
                    data.len()
                );
                Attachment {
                    content_type,
                    file_path: Some(file_path.to_string_lossy().to_string()),
                    file_name,
                    width,
                    height,
                    size,
                }
            } else {
                warn!("Failed to write attachment to disk");
                Attachment {
                    content_type,
                    file_path: None,
                    file_name,
                    width,
                    height,
                    size,
                }
            }
        }
        Err(e) => {
            warn!("Failed to download attachment: {}", e);
            Attachment {
                content_type,
                file_path: None,
                file_name,
                width,
                height,
                size,
            }
        }
    }
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    const ALICE: &str = "11111111-2222-3333-4444-555555555555";
    const BOB: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    fn mention(start: u32, length: u32, uuid: &str, name: &str) -> Mention {
        Mention { start, length, uuid: uuid.into(), name: name.into() }
    }

    fn at(text: &str, m: &Mention) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16(&units[m.start as usize..(m.start + m.length) as usize]).unwrap()
    }

    #[test]
    fn placeholders_become_names_at_utf16_offsets() {
        // The emoji is two UTF-16 units, and "Zoë" is longer in UTF-8 than UTF-16
        let mut mentions = vec![mention(8, 1, BOB, "Bob"), mention(3, 1, ALICE, "Zoë 🎈")];
        let body = replace_mention_placeholders("👋 \u{FFFC} and\u{FFFC}!", &mut mentions);
        assert_eq!(body, "👋 @Zoë 🎈 and@Bob!");
        assert_eq!(at(&body, &mentions[0]), "@Zoë 🎈");
        assert_eq!(at(&body, &mentions[1]), "@Bob");
    }

    #[test]
    fn invalid_ranges_are_dropped() {
        let mut mentions = vec![mention(0, 1, ALICE, "A"), mention(0, 1, BOB, "B"), mention(9, 1, BOB, "B")];
        assert_eq!(replace_mention_placeholders("\u{FFFC} hi", &mut mentions), "@A hi");
        assert_eq!(mentions.len(), 1);
        assert_eq!(encode_mentions("hi", &[mention(1, 5, ALICE, "A")]), ("hi".into(), vec![]));
    }

    #[test]
    fn encoding_round_trips_without_leaking_names() {
        let text = "👋 @Zoë 🎈 and @Bob";
        let sent = [mention(3, 7, ALICE, "Zoë 🎈"), mention(15, 4, BOB, "Bob")];
        let (body, ranges) = encode_mentions(text, &sent);
        assert_eq!(body, "👋 \u{FFFC} and \u{FFFC}");
        assert_eq!(mentions_protocol_version(&ranges), Some(6));

        let raw = extract_mentions(&ranges);
        assert_eq!(raw, vec![(3, 1, ALICE.to_string()), (9, 1, BOB.to_string())]);
        let mut back: Vec<Mention> = raw
            .iter()
            .zip(["Zoë 🎈", "Bob"])
            .map(|((s, l, u), n)| mention(*s, *l, u, n))
            .collect();
        assert_eq!(replace_mention_placeholders(&body, &mut back), text);
        assert_eq!((back[1].start, back[1].length), (15, 4));
    }
}
