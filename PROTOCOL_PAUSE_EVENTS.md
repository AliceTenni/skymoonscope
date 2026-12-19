# Protocol Pause/Resume Events

## Overview

This document describes the protocol pause/resume event system that provides observable state transitions for protocol pauses and resumes. Without emitting events when the protocol state changes, monitoring dashboards would remain blind to these critical operational events.

## Acceptance Criteria

✅ `pause()` emits `ProtocolPaused { initiator, timestamp }`.
✅ `unpause()` emits `ProtocolResumed { initiator, timestamp }`.

## Architecture

### Event Types

The protocol pause/resume events are part of the `SimulationEvent` enum, which follows the existing broadcast pattern used for all other system events.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolPausedPayload {
    pub initiator: String,  // e.g., "admin-service", "automation"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolResumedPayload {
    pub initiator: String,  // e.g., "admin-service", "automation"
}

#[serde(tag = "event", rename_all = "snake_case")]
pub enum SimulationEvent {
    // ... existing variants ...
    ProtocolPaused {
        data: ProtocolPausedPayload,
        timestamp: DateTime<Utc>,
    },
    ProtocolResumed {
        data: ProtocolResumedPayload,
        timestamp: DateTime<Utc>,
    },
}
```

### Key Design Decisions

1. **No job_id**: Protocol pause/resume events are global system-level events, not job-specific. The `job_id()` method returns `None` for these events.

2. **Initiator tracking**: Each event captures who triggered the pause/resume (e.g., "admin-service", "automation-system"). This provides audit trail information.

3. **Timestamp**: UTC timestamp is captured at event creation time, enabling precise monitoring and alerting.

4. **Existing broadcast infrastructure**: Events are published through `SimulationBus`, the same broadcast channel used for job execution events. This ensures consistent, observable state transitions across the system.

## Usage

### Publishing Protocol Events

The `emergency_pause_handler` in `/core/src/auth.rs` now emits events when verification is paused or resumed:

```rust
pub async fn emergency_pause_handler(
    State(app_state): State<Arc<crate::AppState>>,
    Extension(state): Extension<Arc<AuthState>>,
    Json(payload): Json<EmergencyPauseRequest>,
) -> Result<Json<EmergencyPauseResponse>, AppError> {
    state.set_verification_paused(payload.paused);

    let event = if payload.paused {
        SimulationBus::protocol_paused("admin-service")
    } else {
        SimulationBus::protocol_resumed("admin-service")
    };
    app_state.simulation_bus.publish(event);
    
    // ... rest of handler
}
```

### Subscribing to Protocol Events

Clients can subscribe to the `SimulationBus` to receive real-time pause/resume notifications:

```rust
let bus = /* get from app state */;
let mut rx = bus.subscribe();

loop {
    match rx.recv().await {
        Ok(message) => {
            match &message.payload {
                SimulationEvent::ProtocolPaused { data, timestamp } => {
                    println!("Protocol paused by {} at {}", data.initiator, timestamp);
                }
                SimulationEvent::ProtocolResumed { data, timestamp } => {
                    println!("Protocol resumed by {} at {}", data.initiator, timestamp);
                }
                _ => {}
            }
        }
        Err(e) => eprintln!("Bus error: {}", e),
    }
}
```

### Event JSON Serialization

Protocol events serialize to JSON in the following format:

```json
{
  "event": "protocol_paused",
  "data": {
    "initiator": "admin-service"
  },
  "timestamp": "2026-04-25T12:00:00.123456Z"
}
```

```json
{
  "event": "protocol_resumed",
  "data": {
    "initiator": "admin-service"
  },
  "timestamp": "2026-04-25T12:00:05.654321Z"
}
```

## Monitoring Integration

### Prometheus Metrics

Event emissions are automatically counted through the existing Prometheus integration:
- Events pass through the broadcast channel and can be consumed by metrics collectors
- Each event includes a timestamp for timing analysis

### WebSocket Streaming

Clients connected to `GET /ws/jobs/<job_id>` receive events that are not job-specific. The filtering logic correctly skips protocol events:

```rust
if event.job_id().map_or(true, |id| id != job_id) {
    continue;  // Skip events not belonging to the requested job
}
```

## Implementation Details

### File Changes

1. **`/core/src/ws.rs`**:
   - Added `ProtocolPausedPayload` and `ProtocolResumedPayload` structs
   - Added `ProtocolPaused` and `ProtocolResumed` variants to `SimulationEvent` enum
   - Updated `job_id()` method to return `Option<&str>` (None for protocol events)
   - Added `protocol_paused()` and `protocol_resumed()` helper methods
   - Added comprehensive tests for new event types

2. **`/core/src/auth.rs`**:
   - Added import for `SimulationBus`
   - Updated `emergency_pause_handler()` to publish events
   - Passes `AppState` through handler state to access `simulation_bus`

## Testing

Comprehensive tests have been added to verify:

1. **protocol_paused_event_emits_with_initiator**: Verifies pause events emit with correct initiator
2. **protocol_resumed_event_emits_with_initiator**: Verifies resume events emit with correct initiator
3. **protocol_events_serialize_correctly**: Verifies JSON serialization format
4. **job_id_method_returns_none_for_protocol_events**: Verifies protocol events have no job_id

Run tests with:
```bash
cargo test protocol_paused
cargo test protocol_resumed
cargo test protocol_events
```

## Backwards Compatibility

- Existing job-specific event handlers continue to work unchanged
- The `job_id()` method now returns `Option<&str>`, requiring callers to handle the None case
- JSON serialization is strictly additive; existing parsers will continue to work

## Future Enhancements

1. **Multiple pause reasons**: Extend `ProtocolPausedPayload` with a `reason` field
2. **User attribution**: Track which user (via JWT claims) initiated the pause
3. **Alerting rules**: Configure alert thresholds on pause duration
4. **Metrics export**: Expose pause/resume frequency through Prometheus
