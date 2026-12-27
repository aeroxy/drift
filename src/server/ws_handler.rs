use axum::{
    Extension,
    extract::{
        ConnectInfo, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::protocol::codec::{
    FRAME_TYPE_CONTROL, FRAME_TYPE_DATA, FRAME_TYPE_DATA_V2, decode_data_frame, decode_frame_type,
    encode_control_frame,
};
use crate::protocol::messages::{CURRENT_PROTOCOL_VERSION, ControlMessage};
use crate::server::{
    AppState, RemoteConnection, ResponseChannel,
    access::WebAccess,
    browser_transfer,
    password_guard::{Attempt, client_address, cooldown_message},
};

pub async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(access): Extension<Arc<WebAccess>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let signed_in = access.is_signed_in(&headers);
    let client = client_address(peer, &headers, state.config.trust_proxy);
    ws.on_upgrade(move |socket| handle_connection(socket, state, client, signed_in))
}

/// `signed_in` covers browser clients only; drift peers prove the password in the
/// handshake below.
async fn handle_connection(
    socket: WebSocket,
    state: Arc<AppState>,
    client: IpAddr,
    signed_in: bool,
) {
    let (mut sender, mut receiver) = socket.split();

    tracing::info!("New WebSocket connection");

    // Send our public key first (server-to-server probe)
    use crate::crypto::handshake::KeyPair;
    let server_keypair = KeyPair::generate();
    let key_exchange = ControlMessage::KeyExchange {
        public_key: server_keypair.public_key_base64(),
        protocol_version: Some(CURRENT_PROTOCOL_VERSION),
    };
    if sender
        .send(Message::Text(
            serde_json::to_string(&key_exchange).unwrap().into(),
        ))
        .await
        .is_err()
    {
        return;
    }

    // Wait for first message to determine connection type
    let first_msg = match receiver.next().await {
        Some(Ok(Message::Text(text))) => text,
        _ => return,
    };

    // KeyExchange response → server-to-server encrypted connection
    if let Ok(ControlMessage::KeyExchange {
        public_key,
        protocol_version,
    }) = serde_json::from_str(&first_msg)
    {
        let connection_id = Uuid::new_v4();
        let peer_version = protocol_version;
        tracing::info!(
            "Server-to-server connection detected, completing handshake (peer version: {:?})",
            peer_version
        );

        use crate::crypto::handshake::{
            decode_public_key, derive_shared_secret, fingerprint, generate_nonce, verify_auth_proof,
        };
        use crate::crypto::stream::CryptoStream;
        use base64::{Engine, engine::general_purpose::STANDARD as BASE64};

        let client_public = match decode_public_key(&public_key) {
            Ok(pk) => pk,
            Err(e) => {
                tracing::error!("Invalid public key: {}", e);
                return;
            }
        };

        let shared_secret = derive_shared_secret(server_keypair.secret, &client_public);
        let crypto = Arc::new(CryptoStream::from_shared_secret(&shared_secret, true));

        // Password authentication: if configured, challenge the client
        if let Some(ref password) = state.config.password {
            let nonce = generate_nonce();
            let challenge = ControlMessage::AuthChallenge {
                nonce: BASE64.encode(&nonce),
            };
            if sender
                .send(Message::Text(
                    serde_json::to_string(&challenge).unwrap().into(),
                ))
                .await
                .is_err()
            {
                return;
            }

            let proof_bytes = match receiver.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(ControlMessage::AuthResponse { proof }) = serde_json::from_str(&text)
                    {
                        match BASE64.decode(&proof) {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                tracing::error!("Invalid auth proof encoding");
                                let _ = sender
                                    .send(Message::Text(
                                        serde_json::to_string(&ControlMessage::Error {
                                            request_id: None,
                                            message: "authentication failed".into(),
                                        })
                                        .unwrap()
                                        .into(),
                                    ))
                                    .await;
                                return;
                            }
                        }
                    } else {
                        tracing::error!(
                            "Expected AuthResponse, got: {}",
                            &text[..text.len().min(100)]
                        );
                        let _ = sender
                            .send(Message::Text(
                                serde_json::to_string(&ControlMessage::Error {
                                    request_id: None,
                                    message: "authentication failed".into(),
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await;
                        return;
                    }
                }
                _ => {
                    tracing::error!("Connection closed during authentication");
                    return;
                }
            };

            let attempt = state.password_guard.attempt(client, || {
                verify_auth_proof(password, &nonce, &shared_secret, &proof_bytes)
            });
            let refusal = match attempt {
                Attempt::Accepted => None,
                Attempt::Wrong => Some("authentication failed".to_string()),
                Attempt::CoolingDown(seconds) => Some(cooldown_message(seconds)),
            };
            if let Some(message) = refusal {
                let _ = sender
                    .send(Message::Text(
                        serde_json::to_string(&ControlMessage::Error {
                            request_id: None,
                            message,
                        })
                        .unwrap()
                        .into(),
                    ))
                    .await;
                return;
            }

            tracing::info!("Password authentication successful");
        }

        if sender
            .send(Message::Text(
                serde_json::to_string(&ControlMessage::HandshakeComplete)
                    .unwrap()
                    .into(),
            ))
            .await
            .is_err()
        {
            return;
        }

        let fp = fingerprint(&shared_secret);
        tracing::info!(
            "Handshake complete, encrypted connection established (fingerprint: {})",
            fp
        );
        *state.fingerprint.write().await = Some(fp);

        // Single unified outbound channel: pre-encoded frames (type byte + payload).
        // All outbound messages — data chunks AND control messages — go through this
        // FIFO queue. The write task encrypts each frame and sends as a binary WS frame.
        let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        // Separate request channel for browser-forwarded requests needing responses
        let (request_tx, mut request_rx) = mpsc::unbounded_channel::<ControlMessage>();

        let pending = Arc::new(Mutex::new(HashMap::<Uuid, ResponseChannel>::new()));
        let pending_order = Arc::new(Mutex::new(VecDeque::<Uuid>::new()));
        let pending_read = pending.clone();
        let pending_order_read = pending_order.clone();

        let crypto_write = crypto.clone();
        let crypto_read = crypto.clone();
        let state_read = state.clone();
        let frame_tx_read = frame_tx.clone();

        // Request handler: routes browser API requests to remote, tracks pending responses
        let frame_tx_request = frame_tx.clone();
        let request_handle = tokio::spawn(async move {
            while let Some(msg) = request_rx.recv().await {
                let json = serde_json::to_string(&msg).unwrap();
                let _ = frame_tx_request.send(encode_control_frame(json.as_bytes()));
            }
        });

        // Write task: encrypt each frame, send as binary WS frame
        let write_handle = tokio::spawn(async move {
            while let Some(frame) = frame_rx.recv().await {
                match crypto_write.encrypt(&frame) {
                    Ok(ciphertext) => {
                        if sender
                            .send(Message::Binary(ciphertext.into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::error!("Encryption failed: {}", e);
                        break;
                    }
                }
            }
        });

        // Read task: decrypt each binary frame, dispatch by type byte
        let read_handle = tokio::spawn(async move {
            while let Some(Ok(msg)) = receiver.next().await {
                match msg {
                    Message::Binary(encrypted_data) => {
                        let plaintext = match crypto_read.decrypt(&encrypted_data) {
                            Ok(p) => p,
                            Err(e) => {
                                tracing::error!("Decryption failed: {}", e);
                                break;
                            }
                        };

                        let (frame_type, payload) = match decode_frame_type(&plaintext) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::error!("Frame decode failed: {}", e);
                                break;
                            }
                        };

                        match frame_type {
                            FRAME_TYPE_DATA | FRAME_TYPE_DATA_V2 => {
                                match decode_data_frame(payload, frame_type) {
                                    Ok((transfer_id, file_index, offset, chunk)) => {
                                        match state_read
                                            .transfer_receiver
                                            .receive_chunk(transfer_id, file_index, offset, chunk)
                                            .await
                                        {
                                            Ok(true) => {
                                                tracing::info!(
                                                    "WS_HANDLER: Sending TransferFinalized for {}",
                                                    transfer_id
                                                );
                                                // Finalized — send TransferFinalized back
                                                let msg = ControlMessage::TransferFinalized {
                                                    id: transfer_id,
                                                };
                                                let json = serde_json::to_string(&msg).unwrap();
                                                let _ = frame_tx_read
                                                    .send(encode_control_frame(json.as_bytes()));
                                            }
                                            Ok(false) => {}
                                            Err(e) => {
                                                tracing::error!("Failed to write chunk: {}", e);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        tracing::error!("Failed to decode data frame: {}", e);
                                        break;
                                    }
                                }
                            }
                            FRAME_TYPE_CONTROL => {
                                let control_msg =
                                    match serde_json::from_slice::<ControlMessage>(payload) {
                                        Ok(m) => m,
                                        Err(e) => {
                                            tracing::error!(
                                                "Failed to parse control message: {}",
                                                e
                                            );
                                            continue;
                                        }
                                    };

                                if let ControlMessage::TransferComplete { id, total_bytes } =
                                    control_msg
                                {
                                    tracing::info!(
                                        "Received TransferComplete: {} ({} bytes)",
                                        id,
                                        total_bytes
                                    );
                                    match state_read
                                        .transfer_receiver
                                        .signal_completion(id, total_bytes)
                                        .await
                                    {
                                        Ok(true) => {
                                            // Finalized — send TransferFinalized back
                                            let msg = ControlMessage::TransferFinalized { id };
                                            let json = serde_json::to_string(&msg).unwrap();
                                            let _ = frame_tx_read
                                                .send(encode_control_frame(json.as_bytes()));
                                        }
                                        Ok(false) => {
                                            // Waiting for remaining chunks; they will auto-finalize
                                        }
                                        Err(e) => {
                                            tracing::error!("Failed to signal completion: {}", e);
                                        }
                                    }
                                    continue;
                                }

                                if let ControlMessage::TransferFinalized { id } = control_msg {
                                    tracing::info!("Received TransferFinalized: {}", id);
                                    let mut pending = state_read.pending_completions.lock().await;
                                    if let Some(tx) = pending.remove(&id) {
                                        let _ = tx.send(Ok(()));
                                    }
                                    continue;
                                }

                                if let ControlMessage::TransferError { id, ref error } = control_msg {
                                    tracing::error!("Received TransferError for {}: {}", id, error);
                                    if state_read.handle_transfer_error(id, error).await {
                                        continue;
                                    }
                                    // No active transfer or pending completion — likely a
                                    // synchronous rejection of a TransferRequest. Fall through
                                    // to the generic response handler below.
                                }

                                if control_msg.is_request() {
                                    tracing::debug!(
                                        "Server handling request from client: {:?}",
                                        control_msg
                                    );
                                    if let Some(response) = handle_server_to_server_request(
                                        &state_read.clone(),
                                        control_msg,
                                    )
                                    .await
                                    {
                                        let json = serde_json::to_string(&response).unwrap();
                                        let _ = frame_tx_read
                                            .send(encode_control_frame(json.as_bytes()));
                                    }
                                } else {
                                    // Response to one of our outgoing requests
                                    let delivered = crate::server::deliver_pending_response(
                                        &pending_read,
                                        &pending_order_read,
                                        control_msg.clone(),
                                        peer_version,
                                    )
                                    .await;
                                    if !delivered {
                                        tracing::warn!("Unhandled control message: {:?}", control_msg);
                                    }
                                }
                            }
                            other => {
                                tracing::warn!("Unknown frame type: {:#x}", other);
                            }
                        }
                    }
                    // Handshake text frames only come before encryption — ignore any after
                    Message::Text(_) => {}
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        // Save any existing remote before overwriting.  This incoming connection
        // may be either the primary peer (--target / /api/connect) or a transient
        // CLI tool (ls / pull / send).  Both are server-to-server encrypted; the
        // only way to distinguish them is by checking whether state.remote is
        // already occupied.
        //
        // We *must* save-and-restore rather than skipping the overwrite, because
        // the server-to-server request handler (handle_server_to_server_request)
        // reads state.remote.frame_tx to route Pull data frames back to the
        // requester.  If we left the original peer's frame_tx in place, Pull data
        // would be sent to the wrong connection.
        //
        // The swap is done under a single write-lock so there is no window where
        // state.remote is None — browser requests are never left without a peer.
        let mut previous_remote = {
            let mut remote = state.remote.write().await;
            let prev = remote.take();
            *remote = Some(RemoteConnection {
                instance_id: connection_id,
                hostname: "remote".to_string(),
                root_dir: "/".to_string(),
                tx: request_tx.clone(),
                pending_requests: pending.clone(),
                pending_request_order: pending_order.clone(),
                frame_tx: frame_tx.clone(),
                task_handles: vec![
                    request_handle.abort_handle(),
                    write_handle.abort_handle(),
                    read_handle.abort_handle(),
                ],
                peer_version,
            });
            prev
        };
        let _ = state
            .browser_events
            .send(ControlMessage::ConnectionStatus { has_remote: true });

        // Send InfoRequest to get client's hostname and root_dir
        let request_id = Uuid::new_v4();
        let (info_tx, info_rx) = tokio::sync::oneshot::channel();
        crate::server::register_pending_response(
            &pending,
            &pending_order,
            request_id,
            info_tx,
            peer_version,
            true,
        )
        .await;
        if request_tx
            .send(ControlMessage::InfoRequest {
                request_id: Some(request_id),
            })
            .is_ok()
        {
            let state_clone = state.clone();
            let pending_cleanup = pending.clone();
            let pending_order_cleanup = pending_order.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(std::time::Duration::from_secs(5), info_rx).await {
                    Ok(Ok(ControlMessage::InfoResponse {
                        hostname, root_dir, ..
                    })) => {
                        let mut remote = state_clone.remote.write().await;
                        if let Some(ref mut remote_conn) = *remote {
                            if remote_conn.instance_id != connection_id {
                                return;
                            }
                            remote_conn.hostname = hostname;
                            remote_conn.root_dir = root_dir;
                        }
                    }
                    _ => {
                        let _ = crate::server::remove_pending_response(
                            &pending_cleanup,
                            &pending_order_cleanup,
                            request_id,
                        )
                        .await;
                    }
                }
            });
        } else {
            let _ = crate::server::remove_pending_response(&pending, &pending_order, request_id)
                .await;
        }

        tokio::select! {
            _ = write_handle => {},
            _ = read_handle => {},
        }

        // Restore the previous remote if one existed.  This connection was
        // transient (CLI tool) and must not leave state.remote = None, which
        // would break subsequent browser requests that forward through the
        // persistent peer link.
        let had_previous_remote = previous_remote.is_some();
        let restored_previous = {
            let mut remote = state.remote.write().await;
            if remote.as_ref().map(|conn| conn.instance_id) == Some(connection_id) {
                *remote = previous_remote.take();
                true
            } else {
                false
            }
        };
        if !restored_previous {
            if let Some(prev) = previous_remote.take() {
                crate::server::abort_remote_connection(prev).await;
            }
            tracing::info!("Server-to-server connection closed");
            return;
        }
        {
            let remote = state.remote.read().await;
            if !had_previous_remote && remote.is_none() {
                *state.fingerprint.write().await = None;
            }
        }
        let has_remote = state.remote.read().await.is_some();
        let _ = state
            .browser_events
            .send(ControlMessage::ConnectionStatus { has_remote });

        tracing::info!("Server-to-server connection closed");
        return;
    }

    // ── Browser connection (plaintext) ─────────────────────────────────────────
    if !signed_in {
        tracing::warn!("Browser connection refused: not signed in");
        return;
    }
    tracing::info!("Browser connection detected, using plaintext");

    let (outgoing_tx, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();

    let write_task = tokio::spawn(async move {
        while let Some(msg) = outgoing_rx.recv().await {
            if sender.send(msg).await.is_err() {
                break;
            }
        }
    });

    if let Ok(control_msg) = serde_json::from_str::<ControlMessage>(&first_msg) {
        handle_browser_message(state.clone(), control_msg, outgoing_tx.clone()).await;
    }

    // Subscribe to broadcast events and forward to this browser.
    // Subscribe BEFORE pushing current status so we don't miss events that fire
    // between the status push and the subscription.
    let mut event_rx = state.browser_events.subscribe();

    // Push current connection status immediately so browsers that connect while
    // a remote is already established (--target at startup, or after /api/connect)
    // don't have to wait for the next state-change event to show the remote panel.
    {
        let has_remote = state.remote.read().await.is_some();
        let status = ControlMessage::ConnectionStatus { has_remote };
        let json = serde_json::to_string(&status).unwrap();
        let _ = outgoing_tx.send(Message::Text(json.into()));
    }
    let outgoing_for_events = outgoing_tx.clone();
    let event_task = tokio::spawn(async move {
        while let Ok(msg) = event_rx.recv().await {
            let json = serde_json::to_string(&msg).unwrap();
            if outgoing_for_events
                .send(Message::Text(json.into()))
                .is_err()
            {
                break;
            }
        }
    });

    let state_clone = state.clone();
    let read_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(text) => {
                    if let Ok(control_msg) = serde_json::from_str::<ControlMessage>(&text) {
                        handle_browser_message(
                            state_clone.clone(),
                            control_msg,
                            outgoing_tx.clone(),
                        )
                        .await;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = write_task => {},
        _ = read_task => {},
        _ = event_task => {},
    }

    tracing::info!("WebSocket connection closed");
}

async fn handle_browser_message(
    state: Arc<AppState>,
    msg: ControlMessage,
    ws_tx: mpsc::UnboundedSender<Message>,
) {
    tracing::debug!("Browser message received: {:?}", msg);
    match msg {
        ControlMessage::TransferRequest {
            id,
            entries,
            direction,
            destination_path,
        } => {
            tracing::info!(
                "Browser TransferRequest: id={}, entries={}, direction={:?}, dest={}",
                id,
                entries.len(),
                direction,
                destination_path
            );
            tokio::spawn(async move {
                browser_transfer::handle_browser_transfer(
                    state,
                    id,
                    entries,
                    direction,
                    destination_path,
                    ws_tx,
                )
                .await;
            });
        }
        _ => {
            if let Some(response) = handle_control_message(&state, msg).await {
                let json = serde_json::to_string(&response).unwrap();
                let _ = ws_tx.send(Message::Text(json.into()));
            }
        }
    }
}

/// Handle requests from the remote server (server-to-server). Never forwards — always local.
async fn handle_server_to_server_request(
    state: &Arc<AppState>,
    msg: ControlMessage,
) -> Option<ControlMessage> {
    match msg {
        ControlMessage::BrowseRequest { request_id, path } => {
            match crate::fileops::browse::list_directory(&state.config.root_dir, &path) {
                Ok(entries) => {
                    let cwd = state
                        .config
                        .root_dir
                        .join(&path)
                        .canonicalize()
                        .unwrap_or_else(|_| state.config.root_dir.clone())
                        .to_string_lossy()
                        .to_string();
                    Some(ControlMessage::BrowseResponse {
                        request_id,
                        hostname: state.config.hostname.clone(),
                        cwd,
                        entries,
                    })
                }
                Err(e) => Some(ControlMessage::Error {
                    request_id,
                    message: e.to_string(),
                }),
            }
        }
        ControlMessage::InfoRequest { request_id } => Some(ControlMessage::InfoResponse {
            request_id,
            hostname: state.config.hostname.clone(),
            root_dir: state.config.root_dir.to_string_lossy().to_string(),
        }),
        ControlMessage::TransferRequest {
            id,
            entries,
            direction,
            destination_path,
        } => {
            tracing::info!(
                "Server received TransferRequest from client: id={}, entries={}, direction={:?}, dest={}",
                id,
                entries.len(),
                direction,
                destination_path
            );

            use crate::protocol::messages::Direction;
            match direction {
                Direction::Push => {
                    tracing::info!(
                        "Accepting push transfer, preparing to receive {} files",
                        entries.len()
                    );
                    state
                        .transfer_receiver
                        .start_transfer(id, entries, destination_path)
                        .await;
                    Some(ControlMessage::TransferAccepted {
                        id,
                        resume_offsets: std::collections::HashMap::new(),
                    })
                }
                Direction::Pull => {
                    tracing::info!(
                        "Accepting pull transfer, will send {} entries",
                        entries.len()
                    );

                    let (frame_tx, peer_version) = {
                        let remote = state.remote.read().await;
                        remote
                            .as_ref()
                            .map(|r| (r.frame_tx.clone(), r.peer_version))
                            .unzip()
                    };
                    let peer_version = peer_version.flatten();

                    let Some(frame_tx) = frame_tx else {
                        return Some(ControlMessage::TransferError {
                            id,
                            error: "No remote connection to send pull data".to_string(),
                        });
                    };

                    let root_dir = state.config.root_dir.clone();
                    tokio::spawn(async move {
                        browser_transfer::send_entries(
                            &root_dir,
                            id,
                            &entries,
                            &frame_tx,
                            peer_version,
                        )
                        .await;
                    });

                    Some(ControlMessage::TransferAccepted {
                        id,
                        resume_offsets: std::collections::HashMap::new(),
                    })
                }
            }
        }
        ControlMessage::Ping { request_id } => Some(ControlMessage::Pong { request_id }),
        _ => None,
    }
}

/// Handle requests from browser (forward to remote if available, else local).
/// BrowseRequest is NOT handled locally when there is no remote — it returns an error
/// to prevent the remote panel from mirroring local files.
async fn handle_control_message(state: &AppState, msg: ControlMessage) -> Option<ControlMessage> {
    if !matches!(msg, ControlMessage::InfoRequest { .. }) {
        let remote = state.remote.read().await;
        if let Some(ref remote_conn) = *remote {
            let request_tx = remote_conn.tx.clone();
            let pending_requests = remote_conn.pending_requests.clone();
            let pending_request_order = remote_conn.pending_request_order.clone();
            let peer_version = remote_conn.peer_version;
            drop(remote);
            let msg = if msg.is_request() && msg.request_id().is_none() {
                msg.with_request_id(Uuid::new_v4())
            } else {
                msg
            };
            let request_id = msg.request_id();
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            if let Some(request_id) = request_id {
                crate::server::register_pending_response(
                    &pending_requests,
                    &pending_request_order,
                    request_id,
                    response_tx,
                    peer_version,
                    true,
                )
                .await;
            }
            if request_tx.send(msg).is_ok() {
                match tokio::time::timeout(std::time::Duration::from_secs(10), response_rx).await {
                    Ok(Ok(response)) => return Some(response),
                    Ok(Err(_)) => {
                        return Some(ControlMessage::Error {
                            request_id,
                            message: "Remote connection lost".to_string(),
                        });
                    }
                    Err(_) => {
                        if let Some(request_id) = request_id {
                            let _ = crate::server::remove_pending_response(
                                &pending_requests,
                                &pending_request_order,
                                request_id,
                            )
                            .await;
                        }
                        return Some(ControlMessage::Error {
                            request_id,
                            message: "Remote timeout".to_string(),
                        });
                    }
                }
            }
            if let Some(request_id) = request_id {
                let _ = crate::server::remove_pending_response(
                    &pending_requests,
                    &pending_request_order,
                    request_id,
                )
                .await;
            }
            // tx.send failed: channel closed
            return Some(ControlMessage::Error {
                request_id,
                message: "Remote connection lost".to_string(),
            });
        }

        // No remote — BrowseRequest must not fall through to local handling
        if let ControlMessage::BrowseRequest { request_id, .. } = &msg {
            return Some(ControlMessage::Error {
                request_id: *request_id,
                message: "No remote connection".to_string(),
            });
        }
    }

    match msg {
        ControlMessage::BrowseRequest { request_id, path } => {
            match crate::fileops::browse::list_directory(&state.config.root_dir, &path) {
                Ok(entries) => {
                    let cwd = state
                        .config
                        .root_dir
                        .join(&path)
                        .canonicalize()
                        .unwrap_or_else(|_| state.config.root_dir.clone())
                        .to_string_lossy()
                        .to_string();
                    Some(ControlMessage::BrowseResponse {
                        request_id,
                        hostname: state.config.hostname.clone(),
                        cwd,
                        entries,
                    })
                }
                Err(e) => Some(ControlMessage::Error {
                    request_id,
                    message: e.to_string(),
                }),
            }
        }
        ControlMessage::InfoRequest { request_id } => Some(ControlMessage::InfoResponse {
            request_id,
            hostname: state.config.hostname.clone(),
            root_dir: state.config.root_dir.to_string_lossy().to_string(),
        }),
        ControlMessage::Ping { request_id } => Some(ControlMessage::Pong { request_id }),
        _ => None,
    }
}
