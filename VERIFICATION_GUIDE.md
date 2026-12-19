# Protocol Pause/Resume Events - Verification Guide

## Quick Verification Checklist

### 1. Event Types Defined ✅

Location: `/core/src/ws.rs` lines 115-130

```rust
pub struct ProtocolPausedPayload { pub initiator: String }
pub struct ProtocolResumedPayload { pub initiator: String }
```

Verify with:
```bash
grep -n "pub struct ProtocolPausedPayload\|pub struct ProtocolResumedPayload" core/src/ws.rs
```

### 2. Enum Variants Added ✅

Location: `/core/src/ws.rs` lines 158-165

```rust
ProtocolPaused { data: ProtocolPausedPayload, timestamp: DateTime<Utc> },
ProtocolResumed { data: ProtocolResumedPayload, timestamp: DateTime<Utc> },
```

Verify with:
```bash
grep -n "ProtocolPaused {" core/src/ws.rs
```

### 3. Helper Methods Added ✅

Location: `/core/src/ws.rs` lines 310-326

Two methods on `SimulationBus`:
- `pub fn protocol_paused(initiator: impl Into<String>) -> SimulationEvent`
- `pub fn protocol_resumed(initiator: impl Into<String>) -> SimulationEvent`

Verify with:
```bash
grep -n "pub fn protocol_paused\|pub fn protocol_resumed" core/src/ws.rs
```

### 4. Events Published ✅

Location: `/core/src/auth.rs` lines 498-504

The `emergency_pause_handler` now publishes events when pause state changes:

```rust
let event = if payload.paused {
    SimulationBus::protocol_paused("admin-service")
} else {
    SimulationBus::protocol_resumed("admin-service")
};
app_state.simulation_bus.publish(event);
```

Verify with:
```bash
grep -n "SimulationBus::protocol_paused\|SimulationBus::protocol_resumed" core/src/auth.rs
```

### 5. job_id() Method Updated ✅

Location: `/core/src/ws.rs` lines 171-178

The method now returns `Option<&str>`:
- Returns `Some(job_id)` for job-specific events
- Returns `None` for protocol events

```rust
pub fn job_id(&self) -> Option<&str> {
    match self {
        Self::Progress { job_id, .. } => Some(job_id),
        // ... other job-specific events ...
        Self::ProtocolPaused { .. } | Self::ProtocolResumed { .. } => None,
    }
}
```

Verify with:
```bash
grep -n "pub fn job_id" core/src/ws.rs -A 8
```

### 6. Filtering Logic Updated ✅

Location: `/core/src/ws.rs` line 392

The WebSocket handler now correctly filters protocol events:

```rust
if event.job_id().map_or(true, |id| id != job_id) {
    continue;  // Skip this event (protocol or non-matching job)
}
```

Verify with:
```bash
grep -n "event.job_id().map_or" core/src/ws.rs
```

### 7. Tests Added ✅

Location: `/core/src/ws.rs` lines 595-657

Five comprehensive tests:
1. `protocol_paused_event_emits_with_initiator`
2. `protocol_resumed_event_emits_with_initiator`
3. `protocol_events_serialize_correctly`
4. `job_id_method_returns_none_for_protocol_events`
5. All existing tests updated to handle `Option<&str>`

Verify with:
```bash
grep -n "#\[tokio::test\]" core/src/ws.rs | tail -10
```

## Functional Verification

### Test Event Serialization

When a protocol pause event is created and serialized:

```rust
let event = SimulationBus::protocol_paused("admin-service");
let json = serde_json::to_string(&event).unwrap();
println!("{}", json);
```

Expected output:
```json
{
  "event": "protocol_paused",
  "data": {
    "initiator": "admin-service"
  },
  "timestamp": "2026-04-25T12:00:00.123456Z"
}
```

### Test Event Publishing

When the emergency pause endpoint is called:

```bash
curl -X POST http://localhost:8080/auth/emergency-pause \
  -H "Content-Type: application/json" \
  -d '{"paused": true}'
```

Expected:
1. The endpoint returns 200 OK
2. A `protocol_paused` event is published to the bus
3. Any subscribers receive: `{ "event": "protocol_paused", "data": { "initiator": "admin-service" }, "timestamp": "..." }`

### Test Event Filtering

When a WebSocket client connects to `/ws/jobs/some-job-id`:

1. Protocol events are silently skipped
2. Only events matching the job ID are forwarded to the client
3. The filtering uses: `event.job_id().map_or(true, |id| id != job_id)`

## Integration Points

### 1. Monitoring Dashboard

Can now listen for protocol pause/resume events by subscribing to:
```
SimulationBus::subscribe()
```

And filtering for:
```json
{ "event": "protocol_paused" }
{ "event": "protocol_resumed" }
```

### 2. Alerting Rules

Example: "Alert if protocol remains paused for >5 minutes"

```
IF event == "protocol_paused" 
  AND current_time - pause_timestamp > 5m
  THEN alert("Long pause detected")
```

### 3. Audit Logging

The `initiator` field tracks who triggered the action:

```
2026-04-25 12:00:00 | protocol_paused | admin-service | 200 active subscribers notified
```

### 4. WebSocket Clients

Clients connected to `/ws/jobs/<id>` will never see protocol events, maintaining job-scoped filtering.

## Code Quality Checks

### Type Safety

All new types are properly typed and serializable:
```bash
cargo check --lib ws
```

Expected: No errors related to ws.rs types.

### Test Coverage

Run specific tests:
```bash
cargo test protocol_paused --lib
cargo test protocol_resumed --lib
cargo test protocol_events_serialize --lib
cargo test job_id_method_returns_none --lib
```

Expected: All tests pass.

### Backwards Compatibility

Existing code that doesn't know about protocol events:
- Continues to receive job-specific events normally
- JSON deserializers handle the new event type gracefully
- No breaking changes to existing event types

## Deployment Validation

Before deploying:

1. **Verify event types compile**: `cargo check --lib ws`
2. **Verify tests pass**: `cargo test --lib ws`
3. **Verify event publishing works**: Check auth.rs handler emits events
4. **Verify filtering logic**: Confirm WebSocket handler skips protocol events
5. **Verify JSON schema**: Confirm events serialize correctly

## Monitoring After Deployment

After deployment, monitor:

1. **Event volume**: Count of `protocol_paused` and `protocol_resumed` events
2. **Initiator diversity**: Check for unexpected initiators
3. **Timing**: Verify timestamps are within system time
4. **Subscriber impact**: Confirm no latency degradation from protocol events

## Troubleshooting

### No Events Published?

Check that:
1. `app_state.simulation_bus` is accessible in handler
2. `State(app_state)` is in handler parameters
3. `SimulationBus::protocol_paused()` is being called

### Events Sent to Wrong Subscribers?

Check that:
1. `job_id()` returns `None` for protocol events
2. `event.job_id().map_or(true, |id| id != job_id)` correctly filters

### Serialization Issues?

Verify:
1. `ProtocolPausedPayload` has `#[derive(Serialize, Deserialize)]`
2. `ProtocolResumedPayload` has `#[derive(Serialize, Deserialize)]`
3. Enum variant has correct `#[serde(tag = "event")]`

## Performance Impact

Expected: Negligible
- Event publishing is O(1) with broadcast channel
- Event types add ~16 bytes to enum (one additional variant with 2 String + DateTime)
- No additional database queries
- No additional network calls (uses existing bus infrastructure)

## Next Steps

Future enhancements could include:

1. **Pause reason**: Add `reason` field to payload
2. **User attribution**: Extract user ID from JWT claims
3. **Pause duration tracking**: Add `expected_resume_time` field
4. **Automatic alerts**: Alert after threshold duration
5. **Metrics export**: Expose pause statistics to Prometheus
