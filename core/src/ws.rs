//! WebSocket streaming for simulation progress (Issue #105).
//!
//! # Design
//!
//! A lightweight pub/sub bus ([`SimulationBus`]) wraps a Tokio
//! [`broadcast`] channel.  Any part of the application that holds an
//! [`Arc<SimulationBus>`] can publish [`SimulationEvent`]s.  The
//! [`JobWorker`](crate::jobs::JobWorker) is the primary publisher; the
//! WebSocket upgrade handler ([`ws_handler`]) is the primary consumer.
//!
//! ## Client protocol
//!
//! Connect with:
//! ```
//! GET /ws/jobs/<job_id>
//! Upgrade: websocket
//! ```
//!
//! The server streams newline-delimited JSON frames until the job
//! reaches a terminal state (`completed` / `failed` / `cancelled`), at
//! which point it sends the final event and closes the connection.
//!
//! ### Event shape
//! ```json
//! {
//!   "event": "progress",
//!   "job_id": "550e8400-e29b-41d4-a716-446655440000",
//!   "data": { "percent": 30, "message": "Running simulation" },
//!   "timestamp": "2026-04-25T12:00:00Z"
//! }
//! ```
//!
//! `event` can be: `progress` | `provider_failover` | `consensus_check`
//! | `completed` | `failed`.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Extension, Path, Query, State,
    },
    http::{header, HeaderMap},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::jobs::JobId;
use crate::trace_propagation::TracedMessage;

// ── Channel capacity ─────────────────────────────────────────────────────────

/// Maximum number of events retained for each subscriber before the oldest
/// unconsumed telemetry events are dropped.
const BUS_CAPACITY: usize = 100;

/// Minimum allowed channel capacity (prevents degenerate single-slot configs).
const BUS_CAPACITY_MIN: usize = 16;

/// Maximum allowed channel capacity (guards against OOM from untrusted config).
const BUS_CAPACITY_MAX: usize = 65_536;

// ── Event types ──────────────────────────────────────────────────────────────

/// Progress update emitted at each stage of job execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressPayload {
    /// Completion percentage (0–100).
    pub percent: i32,
    /// Human-readable status message.
    pub message: String,
}

/// Emitted when the engine fails over to a different RPC provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderFailoverPayload {
    /// Provider that failed / was tripped.
    pub from_provider: String,
    /// Provider now being used.
    pub to_provider: String,
    /// Reason for the failover (e.g. "timeout", "http_error").
    pub reason: String,
}

/// Emitted once per consensus quorum check (only in `consensus` mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusCheckPayload {
    /// Whether all sampled providers agreed on resources + ledger changes.
    pub agreement: bool,
    /// Providers that were queried.
    pub providers: Vec<String>,
    /// Optional human-readable mismatch summary.
    pub detail: Option<String>,
}

/// Emitted when a job finishes successfully — carries the full resource report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedPayload {
    pub cpu_instructions: u64,
    pub ram_bytes: u64,
    pub ledger_read_bytes: u64,
    pub ledger_write_bytes: u64,
    pub transaction_size_bytes: u64,
    pub cost_stroops: u64,
}

/// Emitted when a job fails.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedPayload {
    pub error: String,
    pub error_type: String,
}

/// Emitted when the protocol is paused for maintenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolPausedPayload {
    /// User or system that initiated the pause (e.g., "admin-service", "automation").
    pub initiator: String,
}

/// Emitted when the protocol is resumed from a pause.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolResumedPayload {
    /// User or system that initiated the resume (e.g., "admin-service", "automation").
    pub initiator: String,
}

/// All events that can be published on the [`SimulationBus`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SimulationEvent {
    Progress {
        job_id: String,
        data: ProgressPayload,
        timestamp: DateTime<Utc>,
    },
    ProviderFailover {
        job_id: String,
        data: ProviderFailoverPayload,
        timestamp: DateTime<Utc>,
    },
    ConsensusCheck {
        job_id: String,
        data: ConsensusCheckPayload,
        timestamp: DateTime<Utc>,
    },
    Completed {
        job_id: String,
        data: CompletedPayload,
        timestamp: DateTime<Utc>,
    },
    Failed {
        job_id: String,
        data: FailedPayload,
        timestamp: DateTime<Utc>,
    },
    ProtocolPaused {
        data: ProtocolPausedPayload,
        timestamp: DateTime<Utc>,
    },
    ProtocolResumed {
        data: ProtocolResumedPayload,
        timestamp: DateTime<Utc>,
    },
}

impl SimulationEvent {
    /// Returns the `job_id` string embedded in job-related event variants.
    /// Returns `None` for protocol-level events that don't belong to a specific job.
    pub fn job_id(&self) -> Option<&str> {
        match self {
            Self::Progress { job_id, .. } => Some(job_id),
            Self::ProviderFailover { job_id, .. } => Some(job_id),
            Self::ConsensusCheck { job_id, .. } => Some(job_id),
            Self::Completed { job_id, .. } => Some(job_id),
            Self::Failed { job_id, .. } => Some(job_id),
            Self::ProtocolPaused { .. } | Self::ProtocolResumed { .. } => None,
        }
    }

    /// Returns `true` if this event signals the end of a job.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed { .. } | Self::Failed { .. })
    }
}

// ── Bus ──────────────────────────────────────────────────────────────────────

/// Application-wide pub/sub bus for simulation events.
///
/// Clone the bus cheaply via [`Arc`]; call [`SimulationBus::publish`] from any
/// async context and [`SimulationBus::subscribe`] to get a receiver.
#[derive(Clone)]
pub struct SimulationBus {
    sender: broadcast::Sender<TracedMessage<SimulationEvent>>,
}

impl SimulationBus {
    /// Create a new bus with the default channel capacity (`BUS_CAPACITY`).
    pub fn new() -> Arc<Self> {
        Self::with_capacity(BUS_CAPACITY)
    }

    /// Create a new bus with an explicit channel capacity.
    ///
    /// `capacity` is clamped to `[BUS_CAPACITY_MIN, BUS_CAPACITY_MAX]`; a
    /// request outside that range is logged at `warn` so an operator can see
    /// that their configured `EVENT_BUS_CAPACITY` was adjusted. Memory per
    /// subscriber grows linearly with the capacity, so raising it trades RAM
    /// for fewer dropped events under load.
    /// Slow subscribers that fall more than `capacity` events behind receive
    /// [`RecvError::Lagged`] on the next receive call. Tokio's broadcast channel
    /// drops the oldest unconsumed events, keeping memory bounded per subscriber.
    pub fn with_capacity(capacity: usize) -> Arc<Self> {
        let clamped = capacity.clamp(BUS_CAPACITY_MIN, BUS_CAPACITY_MAX);
        if clamped != capacity {
            tracing::warn!(
                requested = capacity,
                applied = clamped,
                min = BUS_CAPACITY_MIN,
                max = BUS_CAPACITY_MAX,
                "SimulationBus capacity clamped to the allowed range; \
                 memory per subscriber scales with the capacity"
            );
        }
        let (sender, _) = broadcast::channel(clamped);
        Arc::new(Self { sender })
    }

    /// Publish an event.  Returns the number of active subscribers that
    /// received it (0 if nobody is listening, which is perfectly fine).
    pub fn publish(&self, event: SimulationEvent) -> usize {
        self.sender.send(TracedMessage::capture(event)).unwrap_or(0)
    }

    /// Subscribe to the bus.  The returned receiver will lag (and skip events)
    /// if it cannot keep up with the publication rate.
    pub fn subscribe(&self) -> broadcast::Receiver<TracedMessage<SimulationEvent>> {
        self.sender.subscribe()
    }

    // ── Convenience constructors ─────────────────────────────────────────

    pub fn progress(job_id: &JobId, percent: i32, message: impl Into<String>) -> SimulationEvent {
        SimulationEvent::Progress {
            job_id: job_id.to_string(),
            data: ProgressPayload {
                percent,
                message: message.into(),
            },
            timestamp: Utc::now(),
        }
    }

    pub fn provider_failover(
        job_id: &JobId,
        from_provider: impl Into<String>,
        to_provider: impl Into<String>,
        reason: impl Into<String>,
    ) -> SimulationEvent {
        SimulationEvent::ProviderFailover {
            job_id: job_id.to_string(),
            data: ProviderFailoverPayload {
                from_provider: from_provider.into(),
                to_provider: to_provider.into(),
                reason: reason.into(),
            },
            timestamp: Utc::now(),
        }
    }

    pub fn consensus_check(
        job_id: &JobId,
        agreement: bool,
        providers: Vec<String>,
        detail: Option<String>,
    ) -> SimulationEvent {
        SimulationEvent::ConsensusCheck {
            job_id: job_id.to_string(),
            data: ConsensusCheckPayload {
                agreement,
                providers,
                detail,
            },
            timestamp: Utc::now(),
        }
    }

    pub fn completed(
        job_id: &JobId,
        resources: &crate::simulation::SorobanResources,
        cost_stroops: u64,
    ) -> SimulationEvent {
        SimulationEvent::Completed {
            job_id: job_id.to_string(),
            data: CompletedPayload {
                cpu_instructions: resources.cpu_instructions,
                ram_bytes: resources.ram_bytes,
                ledger_read_bytes: resources.ledger_read_bytes,
                ledger_write_bytes: resources.ledger_write_bytes,
                transaction_size_bytes: resources.transaction_size_bytes,
                cost_stroops,
            },
            timestamp: Utc::now(),
        }
    }

    pub fn failed(
        job_id: &JobId,
        error: impl Into<String>,
        error_type: impl Into<String>,
    ) -> SimulationEvent {
        SimulationEvent::Failed {
            job_id: job_id.to_string(),
            data: FailedPayload {
                error: error.into(),
                error_type: error_type.into(),
            },
            timestamp: Utc::now(),
        }
    }

    pub fn protocol_paused(initiator: impl Into<String>) -> SimulationEvent {
        SimulationEvent::ProtocolPaused {
            data: ProtocolPausedPayload {
                initiator: initiator.into(),
            },
            timestamp: Utc::now(),
        }
    }

    pub fn protocol_resumed(initiator: impl Into<String>) -> SimulationEvent {
        SimulationEvent::ProtocolResumed {
            data: ProtocolResumedPayload {
                initiator: initiator.into(),
            },
            timestamp: Utc::now(),
        }
    }
}

impl Default for SimulationBus {
    fn default() -> Self {
        let (sender, _) = broadcast::channel(BUS_CAPACITY);
        Self { sender }
    }
}

// ── Axum extractor alias ─────────────────────────────────────────────────────

/// Shared state slice required by the WebSocket handler.
/// The handler accesses the bus through the main [`AppState`](crate::AppState).
pub struct WsState {
    pub bus: Arc<SimulationBus>,
}

#[derive(Debug, Deserialize)]
pub struct WsAuthQuery {
    token: Option<String>,
}

// ── WebSocket handler ─────────────────────────────────────────────────────────

/// Upgrade handler for `GET /ws/jobs/:job_id`.
///
/// Clients connect with a standard WebSocket handshake; the server streams
/// JSON-serialised [`SimulationEvent`]s until the job reaches a terminal state
/// or the client disconnects.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(query): Query<WsAuthQuery>,
    Path(job_id): Path<String>,
    State(state): State<Arc<crate::AppState>>,
    Extension(auth_state): Extension<Arc<crate::auth::AuthState>>,
) -> Result<impl IntoResponse, crate::errors::AppError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or(query.token.as_deref())
        .ok_or_else(|| crate::errors::AppError::Unauthorized("Missing session token".into()))?;

    auth_state.validate_token(token)?;

    Ok(ws.on_upgrade(move |socket| handle_socket(socket, job_id, state)))
}

async fn handle_socket(mut socket: WebSocket, job_id: String, state: Arc<crate::AppState>) {
    tracing::info!(job_id = %job_id, "WebSocket client connected");

    let mut rx = state.simulation_bus.subscribe();

    loop {
        tokio::select! {
            // Receive next event from the bus
            result = rx.recv() => {
                match result {
                    Ok(message) => {
                        let dispatch_span = tracing::info_span!("simulation_event_dispatch");
                        message.set_parent(&dispatch_span);
                        let _dispatch_guard = dispatch_span.enter();
                        let event = message.payload;
                        // Only forward events belonging to the requested job
                        if event.job_id().map_or(true, |id| id != job_id) {
                            continue;
                        }

                        let is_terminal = event.is_terminal();

                        let json = match serde_json::to_string(&event) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!(
                                    job_id = %job_id,
                                    error = %e,
                                    "Failed to serialise SimulationEvent"
                                );
                                continue;
                            }
                        };

                        if socket.send(Message::Text(json)).await.is_err() {
                            // Client disconnected
                            break;
                        }

                        if is_terminal {
                            // Close gracefully after the terminal event
                            let _ = socket.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            job_id = %job_id,
                            skipped = n,
                            "WebSocket consumer lagged — events were skipped"
                        );
                        
                        // Send explicit lagged notification to the client
                        let lagged_event = SimulationEvent::Lagged {
                            job_id: job_id.clone(),
                            data: LaggedPayload { dropped: n },
                            timestamp: Utc::now(),
                        };
                        
                        let json = match serde_json::to_string(&lagged_event) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!(
                                    job_id = %job_id,
                                    error = %e,
                                    "Failed to serialise Lagged event"
                                );
                                continue;
                            }
                        };
                        
                        if socket.send(Message::Text(json)).await.is_err() {
                            // Client disconnected
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Bus was dropped — server shutting down
                        break;
                    }
                }
            }

            // Echo / ping handling: consume incoming messages from the client
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = socket.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {} // ignore text/binary frames from the client
                }
            }
        }
    }

    tracing::info!(job_id = %job_id, "WebSocket client disconnected");
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bus_publish_and_receive() {
        let bus = SimulationBus::new();
        let mut rx = bus.subscribe();

        let fake_id = JobId::new();
        let event = SimulationBus::progress(&fake_id, 42, "halfway there");
        bus.publish(event);

        let received = rx.recv().await.expect("should receive event");
        assert_eq!(received.payload.job_id(), fake_id.to_string());
        assert!(!received.payload.is_terminal());
    }

    #[tokio::test]
    async fn terminal_events_are_identified_correctly() {
        let fake_id = JobId::new();

        let progress = SimulationBus::progress(&fake_id, 50, "running");
        assert!(!progress.is_terminal());

        let failed = SimulationBus::failed(&fake_id, "oops", "NetworkError");
        assert!(failed.is_terminal());

        let resources = crate::simulation::SorobanResources {
            cpu_instructions: 1000,
            ram_bytes: 2048,
            ledger_read_bytes: 128,
            ledger_write_bytes: 64,
            transaction_size_bytes: 512,
        };
        let completed = SimulationBus::completed(&fake_id, &resources, 500);
        assert!(completed.is_terminal());
    }

    #[tokio::test]
    async fn event_json_round_trips() {
        let fake_id = JobId::new();
        let event =
            SimulationBus::provider_failover(&fake_id, "primary-node", "backup-node", "timeout");
        let json = serde_json::to_string(&event).expect("serialise");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["event"], "provider_failover");
        assert_eq!(parsed["data"]["from_provider"], "primary-node");
    }

    #[tokio::test]
    async fn consensus_check_event_serialises() {
        let fake_id = JobId::new();
        let event = SimulationBus::consensus_check(
            &fake_id,
            true,
            vec![
                "node-a".to_string(),
                "node-b".to_string(),
                "node-c".to_string(),
            ],
            None,
        );
        let json = serde_json::to_string(&event).expect("serialise");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed["event"], "consensus_check");
        assert_eq!(parsed["data"]["agreement"], true);
    }

    #[tokio::test]
    async fn slow_subscribers_drop_oldest_events_at_capacity() {
        let bus = SimulationBus::with_capacity(BUS_CAPACITY_MIN);
        let mut rx = bus.subscribe();
        let fake_id = JobId::new();

        for percent in 0..=BUS_CAPACITY_MIN {
            bus.publish(SimulationBus::progress(&fake_id, percent as i32, "progress"));
        }

        let received = rx.recv().await;
        assert!(matches!(
            received,
            Err(broadcast::error::RecvError::Lagged(skipped)) if skipped == 1
        ));

        let newest = rx.recv().await.expect("newest event should remain");
        assert_eq!(newest.payload.job_id(), fake_id.to_string());
        if let SimulationEvent::Progress { data, .. } = newest.payload {
            assert_eq!(data.percent, BUS_CAPACITY_MIN as i32);
        } else {
            panic!("expected progress event");
        }
    }

    #[tokio::test]
    async fn requested_capacity_is_clamped() {
        let bus = SimulationBus::with_capacity(1);
        let mut rx = bus.subscribe();
        let fake_id = JobId::new();

        for percent in 0..BUS_CAPACITY_MIN {
            bus.publish(SimulationBus::progress(&fake_id, percent as i32, "progress"));
        }

        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
    }

    #[tokio::test]
    async fn no_subscribers_does_not_panic() {
        let bus = SimulationBus::new();
        let fake_id = JobId::new();
        // publish with zero subscribers — should silently return 0
        let n = bus.publish(SimulationBus::progress(&fake_id, 10, "start"));
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn slow_client_lagged_events_dropped() {
        let bus = SimulationBus::with_capacity(16);
        let mut rx = bus.subscribe();
        let fake_id = JobId::new();

        // Publish more events than capacity without consuming
        for i in 0..30 {
            bus.publish(SimulationBus::progress(&fake_id, i, format!("tick {}", i)));
        }

        // Slow consumer receives Lagged error when buffer capacity is exceeded
        let res = rx.recv().await;
        assert!(matches!(res, Err(broadcast::error::RecvError::Lagged(_))));
    }

    #[tokio::test]
    async fn protocol_paused_event_emits_with_initiator() {
        let bus = SimulationBus::new();
        let mut rx = bus.subscribe();

        let event = SimulationBus::protocol_paused("admin-service");
        bus.publish(event);

        let received = rx.recv().await.expect("should receive event");
        // Protocol events don't have job_ids
        assert_eq!(received.payload.job_id(), None);

        if let SimulationEvent::ProtocolPaused { data, timestamp } = received.payload {
            assert_eq!(data.initiator, "admin-service");
            // Verify timestamp is recent (within last minute)
            assert!(timestamp.elapsed().map_or(true, |d| d.num_seconds() < 60));
        } else {
            panic!("expected protocol_paused event");
        }
    }

    #[tokio::test]
    async fn protocol_resumed_event_emits_with_initiator() {
        let bus = SimulationBus::new();
        let mut rx = bus.subscribe();

        let event = SimulationBus::protocol_resumed("automation-system");
        bus.publish(event);

        let received = rx.recv().await.expect("should receive event");
        assert_eq!(received.payload.job_id(), None);

        if let SimulationEvent::ProtocolResumed { data, timestamp } = received.payload {
            assert_eq!(data.initiator, "automation-system");
            assert!(timestamp.elapsed().map_or(true, |d| d.num_seconds() < 60));
        } else {
            panic!("expected protocol_resumed event");
        }
    }

    #[tokio::test]
    async fn protocol_events_serialize_correctly() {
        let pause_event = SimulationBus::protocol_paused("admin-service");
        let json = serde_json::to_string(&pause_event).expect("serialise pause");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse pause");
        assert_eq!(parsed["event"], "protocol_paused");
        assert_eq!(parsed["data"]["initiator"], "admin-service");
        assert!(parsed["timestamp"].is_string());

        let resume_event = SimulationBus::protocol_resumed("automation");
        let json = serde_json::to_string(&resume_event).expect("serialise resume");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse resume");
        assert_eq!(parsed["event"], "protocol_resumed");
        assert_eq!(parsed["data"]["initiator"], "automation");
    }

    #[tokio::test]
    async fn job_id_method_returns_none_for_protocol_events() {
        let fake_id = JobId::new();

        let progress = SimulationBus::progress(&fake_id, 50, "running");
        assert_eq!(progress.job_id(), Some(fake_id.to_string().as_str()));

        let paused = SimulationBus::protocol_paused("admin");
        assert_eq!(paused.job_id(), None);

        let resumed = SimulationBus::protocol_resumed("admin");
        assert_eq!(resumed.job_id(), None);
    }
}

