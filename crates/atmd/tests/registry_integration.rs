//! Integration tests for the Registry Actor.
//!
//! These tests verify the registry works correctly as a complete system,
//! testing the spawn_registry() function and RegistryHandle interface.
//!
//! Per CLAUDE.md: Tests CAN use `.unwrap()` and `.expect()` - this is allowed.
//! We test the panic-free behavior of production code through assertions.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers may panic

use atm_core::{AgentType, LifecycleEvent, Model, SessionDomain, SessionId, Tool};
use atmd::registry::{
    spawn_registry, spawn_registry_with_cancel, supervise_actor, ActorStopped, RegistryError,
    RegistryHandle, RemovalReason, SessionEvent, MAX_SESSIONS,
};
use atmd::server::parse_status_line;
use std::future::{poll_fn, Future};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

// ============================================================================
// Test Helpers
// ============================================================================

const EVENT_GUARD: Duration = Duration::from_secs(30);

async fn registered(events: &mut broadcast::Receiver<SessionEvent>, id: &str) {
    let event = timeout(EVENT_GUARD, events.recv())
        .await
        .expect("registration event did not arrive")
        .expect("registry events closed");
    assert!(
        matches!(&event, SessionEvent::Registered { session_id, .. } if session_id.as_str() == id),
        "expected registration for {id}, got {event:?}"
    );
}

/// Helper to create a test session with default values.
fn create_test_session(id: &str) -> SessionDomain {
    SessionDomain::new(
        SessionId::new(id),
        AgentType::GeneralPurpose,
        Model::Sonnet4,
    )
}

/// Helper to create a test session with a specific agent type.
fn create_test_session_with_type(id: &str, agent_type: AgentType) -> SessionDomain {
    SessionDomain::new(SessionId::new(id), agent_type, Model::Sonnet4)
}

// ============================================================================
// Basic Lifecycle Tests
// ============================================================================

#[tokio::test]
async fn test_basic_lifecycle() {
    // Spawn registry
    let handle = spawn_registry();

    // Register
    let session = create_test_session("test-session-1");
    handle
        .register(session)
        .await
        .expect("registration should succeed");

    // Query
    let result = handle.get_session(SessionId::new("test-session-1")).await;
    assert!(result.is_some(), "session should be found");

    // Verify fields
    let view = result.unwrap();
    assert_eq!(view.id.as_str(), "test-session-1");
    assert_eq!(view.model, "Sonnet 4");
    assert_eq!(view.agent_type, "main"); // AgentType::GeneralPurpose.short_name() = "main"
    assert_eq!(view.status_label, "idle"); // New sessions start as Idle

    // Handle should still be connected
    assert!(handle.is_connected());
}

#[tokio::test]
async fn test_register_and_remove() {
    let handle = spawn_registry();

    // Register
    let session = create_test_session("remove-test");
    handle.register(session).await.expect("should register");

    // Verify exists
    assert!(handle
        .get_session(SessionId::new("remove-test"))
        .await
        .is_some());

    // Remove
    handle
        .remove(SessionId::new("remove-test"))
        .await
        .expect("should remove");

    // Verify gone
    assert!(handle
        .get_session(SessionId::new("remove-test"))
        .await
        .is_none());
}

#[tokio::test]
async fn test_duplicate_registration_fails() {
    let handle = spawn_registry();

    // First registration succeeds
    let session1 = create_test_session("duplicate-test");
    handle
        .register(session1)
        .await
        .expect("first should succeed");

    // Second registration with same ID fails
    let session2 = create_test_session("duplicate-test");
    let result = handle.register(session2).await;

    assert!(
        matches!(result, Err(RegistryError::SessionAlreadyExists(_))),
        "expected SessionAlreadyExists error, got: {result:?}"
    );
}

// ============================================================================
// Multiple Sessions Tests
// ============================================================================

#[tokio::test]
async fn test_multiple_sessions() {
    let handle = spawn_registry();

    // Register 5+ sessions
    for i in 0..7 {
        let session = create_test_session(&format!("multi-session-{i}"));
        handle
            .register(session)
            .await
            .unwrap_or_else(|_| panic!("session {i} should register"));
    }

    // Query all sessions
    let sessions = handle.get_all_sessions().await;

    // Verify all present
    assert_eq!(sessions.len(), 7, "should have 7 sessions");

    // Verify each session is findable
    for i in 0..7 {
        let id = SessionId::new(format!("multi-session-{i}"));
        let found = handle.get_session(id).await;
        assert!(found.is_some(), "session {i} should be found");
    }
}

#[tokio::test]
async fn test_sessions_with_different_types() {
    let handle = spawn_registry();

    // Register sessions with different agent types
    let types = [
        ("type-general", AgentType::GeneralPurpose),
        ("type-explore", AgentType::Explore),
        ("type-plan", AgentType::Plan),
        ("type-search", AgentType::FileSearch),
        ("type-review", AgentType::CodeReviewer),
    ];

    for (id, agent_type) in types.iter() {
        let session = create_test_session_with_type(id, agent_type.clone());
        handle.register(session).await.expect("should register");
    }

    let sessions = handle.get_all_sessions().await;
    assert_eq!(sessions.len(), 5);

    // Verify types are preserved
    let explore = handle
        .get_session(SessionId::new("type-explore"))
        .await
        .unwrap();
    assert_eq!(explore.agent_type, "explore");
}

// ============================================================================
// Event Subscription Tests
// ============================================================================

#[tokio::test]
async fn test_event_subscription_registered() {
    let handle = spawn_registry();
    let mut rx = handle.subscribe();

    // Register
    let session = create_test_session("event-test");
    handle.register(session).await.unwrap();

    // Should receive Registered event
    let event = timeout(EVENT_GUARD, rx.recv())
        .await
        .expect("should receive event within timeout")
        .expect("event should be Some");

    match event {
        SessionEvent::Registered {
            session_id,
            agent_type,
        } => {
            assert_eq!(session_id.as_str(), "event-test");
            assert_eq!(agent_type, AgentType::GeneralPurpose);
        }
        _ => panic!("expected Registered event, got {event:?}"),
    }
}

#[tokio::test]
async fn test_event_subscription_removed() {
    let handle = spawn_registry();
    let mut rx = handle.subscribe();

    // Register
    let session = create_test_session("event-remove-test");
    handle.register(session).await.unwrap();

    registered(&mut rx, "event-remove-test").await;

    // Remove
    handle
        .remove(SessionId::new("event-remove-test"))
        .await
        .unwrap();

    // Should receive Removed event
    let event = timeout(EVENT_GUARD, rx.recv())
        .await
        .expect("should receive event within timeout")
        .expect("event should be Some");

    match event {
        SessionEvent::Removed { session_id, reason } => {
            assert_eq!(session_id.as_str(), "event-remove-test");
            assert!(
                matches!(reason, atmd::registry::RemovalReason::Explicit),
                "expected Explicit removal reason"
            );
        }
        _ => panic!("expected Removed event, got {event:?}"),
    }
}

#[tokio::test]
async fn test_event_subscription_hook_event_update() {
    let handle = spawn_registry();
    let mut rx = handle.subscribe();

    // Register
    let session = create_test_session("hook-event-test");
    handle.register(session).await.unwrap();

    registered(&mut rx, "hook-event-test").await;

    // Apply lifecycle event
    handle
        .apply_lifecycle_event(
            SessionId::new("hook-event-test"),
            LifecycleEvent::ToolCallStart {
                name: Tool::Bash,
                tool_use_id: None,
                input: None,
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .unwrap();

    // Should receive Updated event
    let event = timeout(EVENT_GUARD, rx.recv())
        .await
        .expect("should receive event within timeout")
        .expect("event should be Some");

    match event {
        SessionEvent::Updated { session, .. } => {
            assert_eq!(session.id.as_str(), "hook-event-test");
            assert_eq!(session.status_label, "working");
            assert_eq!(session.activity_detail, Some("Bash".to_string()));
        }
        _ => panic!("expected Updated event, got {event:?}"),
    }
}

// ============================================================================
// Capacity Limit Tests
// ============================================================================

#[tokio::test]
async fn test_capacity_limit() {
    let handle = spawn_registry();

    // Register MAX_SESSIONS
    for i in 0..MAX_SESSIONS {
        let session = create_test_session(&format!("capacity-session-{i}"));
        let result = handle.register(session).await;
        assert!(
            result.is_ok(),
            "session {i} should register, got {result:?}"
        );
    }

    // Verify count
    let sessions = handle.get_all_sessions().await;
    assert_eq!(sessions.len(), MAX_SESSIONS);

    // Try one more - should fail
    let overflow_session = create_test_session("session-overflow");
    let result = handle.register(overflow_session).await;

    assert!(
        matches!(
            result,
            Err(RegistryError::RegistryFull { max: MAX_SESSIONS })
        ),
        "expected RegistryFull error with max={MAX_SESSIONS}, got {result:?}"
    );
}

#[tokio::test]
async fn test_capacity_after_removal() {
    let handle = spawn_registry();

    // Fill to capacity
    for i in 0..MAX_SESSIONS {
        let session = create_test_session(&format!("cap-remove-{i}"));
        handle.register(session).await.expect("should register");
    }

    // Verify full
    let overflow = create_test_session("should-fail");
    assert!(matches!(
        handle.register(overflow).await,
        Err(RegistryError::RegistryFull { .. })
    ));

    // Remove one
    handle
        .remove(SessionId::new("cap-remove-0"))
        .await
        .expect("should remove");

    // Now can register again
    let new_session = create_test_session("new-after-remove");
    handle
        .register(new_session)
        .await
        .expect("should register after removal");

    // Still at capacity
    assert_eq!(handle.get_all_sessions().await.len(), MAX_SESSIONS);
}

// ============================================================================
// Stale Session Cleanup Tests
// ============================================================================

#[tokio::test]
async fn test_cleanup_fresh_sessions_not_removed() {
    let handle = spawn_registry();

    // Register fresh session
    let session = create_test_session("fresh-session");
    handle.register(session).await.unwrap();

    // Trigger cleanup
    handle.cleanup_stale().await;

    // The following same-handle reply fences the queued cleanup command.
    // Fresh session should still exist
    assert!(
        handle
            .get_session(SessionId::new("fresh-session"))
            .await
            .is_some(),
        "fresh session should not be removed"
    );
}

// Note: Testing dead-process cleanup requires sessions with real PIDs
// that have terminated. The unit tests in actor/tests.rs provide coverage
// for the cleanup logic using synthetic PIDs.

// ============================================================================
// Concurrent Access Tests
// ============================================================================

#[tokio::test]
async fn test_concurrent_registration() {
    let handle = spawn_registry();

    // Spawn multiple tasks to register sessions concurrently
    let mut handles = Vec::new();
    for i in 0..10 {
        let h = handle.clone();
        let task = tokio::spawn(async move {
            let session = create_test_session(&format!("concurrent-{i}"));
            h.register(session).await
        });
        handles.push(task);
    }

    // Wait for all to complete
    let mut results = Vec::new();
    for task in handles {
        let result = task.await.expect("task should complete");
        results.push(result);
    }

    // All should succeed
    for (i, result) in results.iter().enumerate() {
        assert!(result.is_ok(), "registration {i} failed: {result:?}");
    }

    // Verify all sessions registered
    let sessions = handle.get_all_sessions().await;
    assert_eq!(sessions.len(), 10);
}

#[tokio::test]
async fn test_concurrent_queries() {
    let handle = spawn_registry();

    // Pre-register some sessions
    for i in 0..5 {
        let session = create_test_session(&format!("query-{i}"));
        handle.register(session).await.unwrap();
    }

    // Spawn multiple concurrent queries
    let mut query_handles = Vec::new();
    for _ in 0..20 {
        let h = handle.clone();
        let task = tokio::spawn(async move { h.get_all_sessions().await });
        query_handles.push(task);
    }

    // All queries should return consistent results
    let mut results = Vec::new();
    for task in query_handles {
        let result = task.await.expect("query should complete");
        results.push(result);
    }

    for result in results {
        assert_eq!(result.len(), 5, "each query should see 5 sessions");
    }
}

#[tokio::test]
async fn test_concurrent_mixed_operations() {
    let handle = spawn_registry();

    // Pre-register some sessions
    for i in 0..3 {
        let session = create_test_session(&format!("mixed-{i}"));
        handle.register(session).await.unwrap();
    }

    // Spawn mix of operations concurrently
    let mut tasks = Vec::new();

    // Query tasks
    for _ in 0..5 {
        let h = handle.clone();
        tasks.push(tokio::spawn(async move {
            let _ = h.get_all_sessions().await;
            Ok::<_, RegistryError>(())
        }));
    }

    // Register new sessions
    for i in 0..3 {
        let h = handle.clone();
        let id = format!("new-mixed-{i}");
        tasks.push(tokio::spawn(async move {
            let session = create_test_session(&id);
            h.register(session).await
        }));
    }

    // Get specific session tasks
    for i in 0..3 {
        let h = handle.clone();
        let id = SessionId::new(format!("mixed-{i}"));
        tasks.push(tokio::spawn(async move {
            let _ = h.get_session(id).await;
            Ok::<_, RegistryError>(())
        }));
    }

    // Wait for all
    let mut results = Vec::new();
    for task in tasks {
        let result = task.await.expect("task should complete");
        results.push(result);
    }

    // All should succeed
    for result in results {
        assert!(result.is_ok(), "operation failed: {result:?}");
    }

    // Final state should have 6 sessions (3 original + 3 new)
    let sessions = handle.get_all_sessions().await;
    assert_eq!(sessions.len(), 6);
}

// ============================================================================
// Hook Event Tests
// ============================================================================

#[tokio::test]
async fn test_hook_event_pre_tool_use() {
    let handle = spawn_registry();

    // Register
    let session = create_test_session("hook-pre");
    handle.register(session).await.unwrap();

    // Apply PreToolUse
    handle
        .apply_lifecycle_event(
            SessionId::new("hook-pre"),
            LifecycleEvent::ToolCallStart {
                name: Tool::Write,
                tool_use_id: None,
                input: None,
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .expect("should apply lifecycle event");

    // Verify status changed to working
    let view = handle
        .get_session(SessionId::new("hook-pre"))
        .await
        .unwrap();
    assert_eq!(view.status_label, "working");
    assert_eq!(view.activity_detail, Some("Write".to_string()));
}

#[tokio::test]
async fn test_hook_event_post_tool_use() {
    let handle = spawn_registry();

    // Register
    let session = create_test_session("hook-post");
    handle.register(session).await.unwrap();

    // Apply PreToolUse first
    handle
        .apply_lifecycle_event(
            SessionId::new("hook-post"),
            LifecycleEvent::ToolCallStart {
                name: Tool::Bash,
                tool_use_id: None,
                input: None,
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .unwrap();

    // Then PostToolUse
    handle
        .apply_lifecycle_event(
            SessionId::new("hook-post"),
            LifecycleEvent::ToolCallEnd {
                name: Tool::Bash,
                tool_use_id: None,
                is_error: false,
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .expect("should apply lifecycle event");

    // Verify status changed to working (thinking is now Working in 3-state model)
    let view = handle
        .get_session(SessionId::new("hook-post"))
        .await
        .unwrap();
    assert_eq!(view.status_label, "working");
}

#[tokio::test]
async fn test_hook_event_nonexistent_session() {
    let handle = spawn_registry();

    // Apply lifecycle event to non-existent session
    // This should succeed silently - hook events race with status line updates,
    // so we gracefully ignore hooks for sessions that don't exist yet.
    let result = handle
        .apply_lifecycle_event(
            SessionId::new("nonexistent"),
            LifecycleEvent::ToolCallStart {
                name: Tool::Bash,
                tool_use_id: None,
                input: None,
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await;

    assert!(
        result.is_ok(),
        "hook events for non-existent sessions should be silently ignored"
    );
}

#[tokio::test]
async fn test_hook_event_session_end() {
    let handle = spawn_registry();
    let mut rx = handle.subscribe();

    // Register a session
    let session = create_test_session("session-end-test");
    handle.register(session).await.unwrap();

    registered(&mut rx, "session-end-test").await;

    // Apply SessionEnd hook
    handle
        .apply_lifecycle_event(
            SessionId::new("session-end-test"),
            LifecycleEvent::SessionEnd { reason: None },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .expect("should apply SessionEnd event");

    // Session should be removed
    assert!(
        handle
            .get_session(SessionId::new("session-end-test"))
            .await
            .is_none(),
        "session should be removed after SessionEnd"
    );

    // Should receive Removed event with SessionEnded reason
    let event = timeout(EVENT_GUARD, rx.recv())
        .await
        .expect("should receive event within timeout")
        .expect("event should be Some");

    match event {
        SessionEvent::Removed { session_id, reason } => {
            assert_eq!(session_id.as_str(), "session-end-test");
            assert!(
                matches!(reason, RemovalReason::SessionEnded),
                "expected SessionEnded removal reason, got: {reason:?}"
            );
        }
        _ => panic!("expected Removed event, got {event:?}"),
    }
}

#[tokio::test]
async fn test_hook_event_session_end_nonexistent() {
    let handle = spawn_registry();

    // Apply SessionEnd to non-existent session (race condition scenario)
    let result = handle
        .apply_lifecycle_event(
            SessionId::new("nonexistent-for-end"),
            LifecycleEvent::SessionEnd { reason: None },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await;

    // Should succeed silently (not error)
    assert!(
        result.is_ok(),
        "SessionEnd for non-existent session should succeed silently"
    );
}

// ============================================================================
// Error Handling Tests
// ============================================================================

#[tokio::test]
async fn test_remove_nonexistent_session() {
    let handle = spawn_registry();

    let result = handle.remove(SessionId::new("does-not-exist")).await;

    assert!(
        matches!(result, Err(RegistryError::SessionNotFound(_))),
        "expected SessionNotFound error, got {result:?}"
    );
}

#[tokio::test]
async fn test_get_nonexistent_session_returns_none() {
    let handle = spawn_registry();

    let result = handle.get_session(SessionId::new("nonexistent")).await;

    assert!(
        result.is_none(),
        "should return None for nonexistent session"
    );
}

// ============================================================================
// Handle Clone Tests
// ============================================================================

#[tokio::test]
async fn test_handle_cloning() {
    let handle1 = spawn_registry();
    let handle2 = handle1.clone();

    // Register via handle1
    let session = create_test_session("clone-test");
    handle1.register(session).await.unwrap();

    // Query via handle2
    let result = handle2.get_session(SessionId::new("clone-test")).await;
    assert!(
        result.is_some(),
        "cloned handle should see registered session"
    );

    // Both handles should be connected
    assert!(handle1.is_connected());
    assert!(handle2.is_connected());
}

#[tokio::test]
async fn test_multiple_subscribers() {
    let handle = spawn_registry();

    // Create multiple subscribers
    let mut rx1 = handle.subscribe();
    let mut rx2 = handle.subscribe();
    let mut rx3 = handle.subscribe();

    // Register a session
    let session = create_test_session("multi-sub-test");
    handle.register(session).await.unwrap();

    // All subscribers should receive the event
    let event1 = timeout(EVENT_GUARD, rx1.recv())
        .await
        .expect("rx1 should receive")
        .expect("event1 should be Some");
    let event2 = timeout(EVENT_GUARD, rx2.recv())
        .await
        .expect("rx2 should receive")
        .expect("event2 should be Some");
    let event3 = timeout(EVENT_GUARD, rx3.recv())
        .await
        .expect("rx3 should receive")
        .expect("event3 should be Some");

    // All should be Registered events
    assert!(matches!(event1, SessionEvent::Registered { .. }));
    assert!(matches!(event2, SessionEvent::Registered { .. }));
    assert!(matches!(event3, SessionEvent::Registered { .. }));
}

// ============================================================================
// Session View Field Tests
// ============================================================================

#[tokio::test]
async fn test_session_view_fields() {
    let handle = spawn_registry();

    let session = SessionDomain::new(
        SessionId::new("8e11bfb5-7dc2-432b-9206-928fa5c35731"),
        AgentType::Explore,
        Model::Opus45,
    );
    handle.register(session).await.unwrap();

    let view = handle
        .get_session(SessionId::new("8e11bfb5-7dc2-432b-9206-928fa5c35731"))
        .await
        .unwrap();

    // Verify view fields are correctly populated
    assert_eq!(view.id_short, "8e11bfb5");
    assert_eq!(view.agent_type, "explore");
    assert_eq!(view.model, "Opus 4.5");
    assert_eq!(view.status_label, "idle"); // New sessions start as Idle
    assert!(!view.needs_attention);
}

// ============================================================================
// Cleanup Fire-and-Forget Test
// ============================================================================

#[tokio::test]
async fn test_cleanup_dead_processes_is_fire_and_forget() {
    let handle = spawn_registry();

    // cleanup_stale should complete quickly without waiting for result
    let start = std::time::Instant::now();
    handle.cleanup_stale().await;
    let elapsed = start.elapsed();

    // Should be nearly instant (fire-and-forget)
    assert!(
        elapsed < Duration::from_millis(100),
        "cleanup_stale took too long: {elapsed:?}"
    );
}

// ============================================================================
// Status Line Update Tests (via auto-registration)
// ============================================================================

#[tokio::test]
async fn test_update_from_status_line_auto_registers() {
    let handle = spawn_registry();

    // Use the current process PID (a real PID that set_pid can validate)
    let current_pid = std::process::id();

    // Update for non-existent session should auto-register
    // Note: PID is required for auto-registration with PID-as-primary-key design
    let status_json = serde_json::json!({
        "session_id": "auto-register-test",
        "pid": current_pid,
        "model": {"id": "claude-sonnet-4-20250514"},
        "cost": {"total_cost_usd": 0.15, "total_duration_ms": 10000},
        "context_window": {"total_input_tokens": 2500, "context_window_size": 200000}
    });

    let (pid, data) = parse_status_line(status_json).unwrap();
    let result = handle
        .update_from_status_line(
            SessionId::new("auto-register-test"),
            pid,
            data,
            atm_core::Harness::ClaudeCode,
        )
        .await;

    assert!(result.is_ok(), "auto-registration should succeed");

    // Session should now exist
    let view = handle
        .get_session(SessionId::new("auto-register-test"))
        .await;
    assert!(view.is_some(), "auto-registered session should be findable");
}

#[tokio::test]
async fn test_update_from_status_line_updates_existing() {
    let handle = spawn_registry();

    // First register normally
    let session = create_test_session("update-test");
    handle.register(session).await.unwrap();

    // Then update via status line
    let status_json = serde_json::json!({
        "session_id": "update-test",
        "model": {"id": "claude-sonnet-4-20250514"},
        "cost": {"total_cost_usd": 0.50, "total_duration_ms": 30000},
        "context_window": {"total_input_tokens": 10000, "context_window_size": 200000}
    });

    let (pid, data) = parse_status_line(status_json).unwrap();
    let result = handle
        .update_from_status_line(
            SessionId::new("update-test"),
            pid,
            data,
            atm_core::Harness::ClaudeCode,
        )
        .await;

    assert!(result.is_ok(), "update should succeed");

    // Verify cost was updated
    let view = handle
        .get_session(SessionId::new("update-test"))
        .await
        .unwrap();
    assert!(
        view.cost_usd > 0.4,
        "cost should be updated to ~0.50, got {}",
        view.cost_usd
    );
}

// ============================================================================
// Phase 1: Subagent & Project Field Tests
// ============================================================================

#[tokio::test]
async fn test_hook_event_forwards_agent_fields() {
    let handle = spawn_registry();
    let mut rx = handle.subscribe();

    // Register a parent session
    let session = create_test_session("parent-for-subagent");
    handle.register(session).await.unwrap();

    registered(&mut rx, "parent-for-subagent").await;

    // Send SubagentStart hook with agent_id and agent_type
    handle
        .apply_lifecycle_event(
            SessionId::new("parent-for-subagent"),
            LifecycleEvent::ChildSessionStart {
                id: Some("subagent-001".into()),
                role: Some("explore".into()),
            },
            atm_core::Harness::Unknown,
            None,
            None,
        )
        .await
        .expect("SubagentStart hook should succeed");

    // The parent session should still be accessible
    let view = handle
        .get_session(SessionId::new("parent-for-subagent"))
        .await
        .expect("parent session should exist");
    // A child's start leaves the parent's status alone, so it stays idle
    assert_eq!(view.status_label, "idle");
}

#[tokio::test]
async fn test_project_resolution_on_discovery() {
    // This test verifies that project resolution functions work correctly
    // when given a real git repo path. The functions are in atmd and
    // will be wired into the actor in a later phase.
    use atmd::project::{resolve_project_root, resolve_worktree_info};
    use std::fs;

    let handle = spawn_registry();

    // Create a temp dir with a .git directory to simulate a git repo
    let dir = tempfile::tempdir().unwrap();
    let repo_path = dir.path().join("myproject");
    fs::create_dir_all(repo_path.join(".git")).unwrap();
    fs::create_dir_all(repo_path.join("src")).unwrap();
    fs::write(repo_path.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let working_dir = repo_path.join("src");
    let cwd_str = working_dir.to_str().unwrap();

    // Verify project resolution works
    let project_root = resolve_project_root(cwd_str);
    assert_eq!(
        project_root,
        Some(repo_path.to_string_lossy().to_string()),
        "should resolve project root from subdirectory"
    );

    // Verify worktree info resolution
    let (wt_path, branch) = resolve_worktree_info(repo_path.to_str().unwrap());
    assert_eq!(wt_path, Some(repo_path.to_str().unwrap().to_string()));
    assert_eq!(branch, Some("main".to_string()));

    // Register a discovered session with this working directory
    let current_pid = std::process::id();
    handle
        .register_discovered(
            SessionId::new("project-test-session"),
            current_pid,
            working_dir.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .expect("discovery registration should succeed");

    // Verify session was registered with working_directory populated
    let view = handle
        .get_session(SessionId::new("project-test-session"))
        .await
        .expect("session should exist");

    // working_directory should be set from the discovery path
    assert!(
        view.working_directory.is_some(),
        "working_directory should be populated from discovery"
    );
}

// ============================================================================
// CWD Change Detection Tests
// ============================================================================

/// Keep the real spawned actor, but join its aborted maintenance sources and
/// fence any already-queued refresh before registering a session. Only the
/// command under test can request git work, regardless of wall-clock load.
struct GitRegistry {
    handle: RegistryHandle,
    actor: tokio::task::JoinHandle<()>,
    cancel: CancellationToken,
}

impl GitRegistry {
    async fn spawn() -> Self {
        let cancel = CancellationToken::new();
        let (handle, tasks) = spawn_registry_with_cancel(cancel.clone());
        for task in tasks.maintenance {
            task.abort();
            let result = timeout(EVENT_GUARD, task).await.expect("maintenance join");
            if let Err(error) = result {
                assert!(error.is_cancelled(), "maintenance panicked: {error}");
            }
        }
        // An actor reply orders any tick queued before its source stopped.
        timeout(EVENT_GUARD, handle.get_all_sessions())
            .await
            .expect("refresh command fence");
        Self {
            handle,
            actor: tasks.actor,
            cancel,
        }
    }

    async fn shutdown(mut self) {
        self.cancel.cancel();
        timeout(EVENT_GUARD, &mut self.actor)
            .await
            .expect("registry shutdown")
            .expect("registry actor panicked");
    }
}

impl Drop for GitRegistry {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Subscribe before the action, then await its matching git-result update.
/// Events already queued before this wait are consumed without snapshot polls.
async fn view_with_branch(
    events: &mut broadcast::Receiver<SessionEvent>,
    id: &str,
    branch: &str,
) -> Option<atm_core::SessionView> {
    timeout(EVENT_GUARD, async {
        loop {
            if let SessionEvent::Updated { session, .. } = events.recv().await.unwrap() {
                if session.id.as_str() == id && session.worktree_branch.as_deref() == Some(branch) {
                    return Some(*session);
                }
            }
        }
    })
    .await
    .expect("matching branch update did not arrive")
}

#[tokio::test]
async fn test_unrelated_refresh_cannot_satisfy_cwd_branch_wait() {
    let (events, mut rx) = broadcast::channel(8);
    let mut unrelated = create_test_session("unrelated-refresh");
    unrelated.worktree_branch = Some("feature-x".into());
    events
        .send(SessionEvent::Updated {
            sequence: 1,
            session: Box::new(atm_core::SessionView::from_domain(&unrelated)),
        })
        .unwrap();

    let waiting = view_with_branch(&mut rx, "cwd-change-test", "feature-x");
    tokio::pin!(waiting);
    poll_fn(|cx| {
        assert!(
            waiting.as_mut().poll(cx).is_pending(),
            "an unrelated refresh cannot satisfy the CWD-change branch wait"
        );
        Poll::Ready(())
    })
    .await;

    let mut target = create_test_session("cwd-change-test");
    target.worktree_branch = Some("main".into());
    events
        .send(SessionEvent::Updated {
            sequence: 2,
            session: Box::new(atm_core::SessionView::from_domain(&target)),
        })
        .unwrap();
    poll_fn(|cx| {
        assert!(
            waiting.as_mut().poll(cx).is_pending(),
            "the target's old branch cannot satisfy the CWD-change branch wait"
        );
        Poll::Ready(())
    })
    .await;

    target.worktree_branch = Some("feature-x".into());
    events
        .send(SessionEvent::Updated {
            sequence: 3,
            session: Box::new(atm_core::SessionView::from_domain(&target)),
        })
        .unwrap();
    let view = waiting.await.unwrap();
    assert_eq!(view.id.as_str(), "cwd-change-test");
    assert_eq!(view.worktree_branch.as_deref(), Some("feature-x"));
}

#[tokio::test]
async fn test_status_line_cwd_change_updates_git_info() {
    let registry = GitRegistry::spawn().await;
    let handle = &registry.handle;
    let mut rx = handle.subscribe();

    // Create two temp repos to simulate a worktree switch
    let dir = tempfile::tempdir().unwrap();
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    std::fs::write(repo_a.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(repo_b.join(".git/HEAD"), "ref: refs/heads/feature-x\n").unwrap();

    let current_pid = std::process::id();

    // Register via discovery in repo_a
    handle
        .register_discovered(
            SessionId::new("cwd-change-test"),
            current_pid,
            repo_a.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .expect("should register");

    let view = view_with_branch(&mut rx, "cwd-change-test", "main")
        .await
        .unwrap();
    assert_eq!(view.worktree_branch.as_deref(), Some("main"));
    assert_eq!(view.project_root.as_deref(), Some(repo_a.to_str().unwrap()));

    // Now send a status line update with cwd pointing to repo_b
    let status_json = serde_json::json!({
        "session_id": "cwd-change-test",
        "pid": current_pid,
        "cwd": repo_b.to_str().unwrap(),
        "model": {"id": "claude-sonnet-4-20250514"},
        "cost": {"total_cost_usd": 0.25, "total_duration_ms": 5000},
        "context_window": {"total_input_tokens": 1000, "context_window_size": 200000}
    });

    let (pid, data) = parse_status_line(status_json).unwrap();
    handle
        .update_from_status_line(
            SessionId::new("cwd-change-test"),
            pid,
            data,
            atm_core::Harness::ClaudeCode,
        )
        .await
        .expect("status update should succeed");

    // Verify git info was re-resolved to repo_b
    let view = view_with_branch(&mut rx, "cwd-change-test", "feature-x")
        .await
        .unwrap();
    assert_eq!(
        view.worktree_branch.as_deref(),
        Some("feature-x"),
        "branch should update to repo_b's branch"
    );
    assert_eq!(
        view.project_root.as_deref(),
        Some(repo_b.to_str().unwrap()),
        "project_root should update to repo_b"
    );
    // Cost should also be updated (not wiped)
    assert!(
        view.cost_usd > 0.2,
        "cost should be updated from status line, got {}",
        view.cost_usd
    );

    registry.shutdown().await;
}

#[tokio::test]
async fn test_status_line_same_cwd_does_not_re_resolve() {
    let registry = GitRegistry::spawn().await;
    let handle = &registry.handle;
    let mut rx = handle.subscribe();

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("same-cwd-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let current_pid = std::process::id();

    // Register via discovery
    handle
        .register_discovered(
            SessionId::new("same-cwd-test"),
            current_pid,
            repo.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .unwrap();

    // Registration's git-result update fences all initial events/lookups.
    view_with_branch(&mut rx, "same-cwd-test", "main")
        .await
        .expect("initial git context");

    // Send status line with SAME cwd
    let status_json = serde_json::json!({
        "session_id": "same-cwd-test",
        "pid": current_pid,
        "cwd": repo.to_str().unwrap(),
        "model": {"id": "claude-sonnet-4-20250514"},
        "cost": {"total_cost_usd": 0.10, "total_duration_ms": 1000},
        "context_window": {"total_input_tokens": 500, "context_window_size": 200000}
    });

    let (pid, data) = parse_status_line(status_json).unwrap();
    handle
        .update_from_status_line(
            SessionId::new("same-cwd-test"),
            pid,
            data,
            atm_core::Harness::ClaudeCode,
        )
        .await
        .unwrap();

    // Session should still have correct info
    let view = view_with_branch(&mut rx, "same-cwd-test", "main")
        .await
        .unwrap();
    assert_eq!(view.worktree_branch.as_deref(), Some("main"));

    registry.shutdown().await;
}

// ============================================================================
// Metadata Preservation on Rescan Tests
// ============================================================================

#[tokio::test]
async fn test_rescan_preserves_metadata_for_existing_pid() {
    let handle = spawn_registry();

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("preserve-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let current_pid = std::process::id();

    // Register via discovery with pending-{pid} id
    handle
        .register_discovered(
            SessionId::new("pending-discover"),
            current_pid,
            repo.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .unwrap();

    // Upgrade via status line (gives it a real session id and cost data)
    let status_json = serde_json::json!({
        "session_id": "real-session-id",
        "pid": current_pid,
        "cwd": repo.to_str().unwrap(),
        "model": {"id": "claude-sonnet-4-20250514"},
        "cost": {"total_cost_usd": 1.50, "total_duration_ms": 60000},
        "context_window": {
            "total_input_tokens": 50000,
            "total_output_tokens": 10000,
            "context_window_size": 200000
        }
    });

    let (pid, data) = parse_status_line(status_json).unwrap();
    handle
        .update_from_status_line(
            SessionId::new("real-session-id"),
            pid,
            data,
            atm_core::Harness::ClaudeCode,
        )
        .await
        .unwrap();

    // Verify cost was accumulated
    let view = handle
        .get_session(SessionId::new("real-session-id"))
        .await
        .expect("session should exist with real id");
    assert!(
        view.cost_usd > 1.0,
        "cost should be ~1.50, got {}",
        view.cost_usd
    );

    // Now simulate a rescan (re-discovery with a new pending id)
    handle
        .register_discovered(
            SessionId::new("pending-rescan"),
            current_pid,
            repo.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .unwrap();

    // Session should still be accessible and metadata preserved
    let view = handle
        .get_session(SessionId::new("real-session-id"))
        .await
        .expect("session should keep its real id");
    assert!(
        view.cost_usd > 1.0,
        "cost should be preserved after rescan (~1.50), got {}",
        view.cost_usd
    );
}

#[tokio::test]
async fn test_rescan_refreshes_git_info() {
    let registry = GitRegistry::spawn().await;
    let handle = &registry.handle;
    let mut rx = handle.subscribe();

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("rescan-git-repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/old-branch\n").unwrap();

    let current_pid = std::process::id();

    // Initial discovery
    handle
        .register_discovered(
            SessionId::new("rescan-git-test"),
            current_pid,
            repo.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .unwrap();

    let view = view_with_branch(&mut rx, "rescan-git-test", "old-branch")
        .await
        .unwrap();
    assert_eq!(view.worktree_branch.as_deref(), Some("old-branch"));

    // Simulate branch change on disk
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/new-branch\n").unwrap();

    // Re-discover (rescan) — should pick up new branch
    handle
        .register_discovered(
            SessionId::new("rescan-git-test-2"),
            current_pid,
            repo.clone(),
            None,
            atm_core::Harness::Unknown,
        )
        .await
        .unwrap();

    let view = view_with_branch(&mut rx, "rescan-git-test-2", "new-branch")
        .await
        .unwrap();
    assert_eq!(
        view.worktree_branch.as_deref(),
        Some("new-branch"),
        "rescan should pick up updated branch"
    );

    registry.shutdown().await;
}

// ============================================================================
// Shutdown Tests
// ============================================================================

#[tokio::test]
async fn test_cancel_stops_and_joins_registry_tasks() {
    let cancel = CancellationToken::new();
    let (handle, tasks) = spawn_registry_with_cancel(cancel.clone());
    handle
        .register(create_test_session("cancel-test"))
        .await
        .expect("registry should work before cancel");

    cancel.cancel();

    // Every task stops, including the maintenance tasks that hold senders.
    timeout(EVENT_GUARD, tasks.actor)
        .await
        .expect("actor should stop on cancel")
        .expect("actor should not panic");
    assert_eq!(tasks.maintenance.len(), 2);
    for task in tasks.maintenance {
        timeout(EVENT_GUARD, task)
            .await
            .expect("maintenance task should stop on cancel")
            .expect("maintenance task should not panic");
    }

    assert!(!handle.is_connected());
    assert!(matches!(
        handle.remove(SessionId::new("cancel-test")).await,
        Err(RegistryError::ChannelClosed)
    ));
}

#[tokio::test]
async fn test_supervise_actor_cancels_when_actor_panics() {
    let cancel = CancellationToken::new();
    // Stand-in for an actor that panics while handling a command
    let actor = tokio::spawn(async { panic!("injected actor panic") });

    let result = timeout(EVENT_GUARD, supervise_actor(actor, cancel.clone()))
        .await
        .expect("supervisor should return once the actor dies");

    assert!(
        matches!(&result, Err(ActorStopped(reason)) if reason.contains("injected actor panic")),
        "unexpected result: {result:?}"
    );
    assert!(
        cancel.is_cancelled(),
        "actor death should cancel the daemon"
    );
}

#[tokio::test]
async fn test_supervise_actor_reports_panic_during_shutdown() {
    let cancel = CancellationToken::new();
    let actor_cancel = cancel.clone();
    // Stand-in for an actor that panics while draining after cancel
    let actor = tokio::spawn(async move {
        actor_cancel.cancelled().await;
        panic!("panic during shutdown");
    });
    cancel.cancel();

    let result = timeout(EVENT_GUARD, supervise_actor(actor, cancel))
        .await
        .expect("supervisor should return once the actor dies");

    assert!(
        matches!(&result, Err(ActorStopped(reason)) if reason.contains("panic during shutdown")),
        "a panic is a failure even after cancel: {result:?}"
    );
}

#[tokio::test]
async fn test_supervise_actor_reports_exit_before_cancel() {
    let cancel = CancellationToken::new();
    // Stand-in for an actor whose channel closed while the daemon still runs
    let actor = tokio::spawn(async {});

    let result = timeout(EVENT_GUARD, supervise_actor(actor, cancel.clone()))
        .await
        .expect("supervisor should return once the actor ends");

    assert!(
        matches!(&result, Err(ActorStopped(reason)) if reason.contains("exited before shutdown")),
        "unexpected result: {result:?}"
    );
    assert!(cancel.is_cancelled(), "actor exit should cancel the daemon");
}

#[tokio::test]
async fn test_supervise_actor_ok_on_shutdown() {
    let cancel = CancellationToken::new();
    let (_handle, tasks) = spawn_registry_with_cancel(cancel.clone());
    let supervisor = tokio::spawn(supervise_actor(tasks.actor, cancel.clone()));

    // Shutdown also stops the actor; that must not count as a failure.
    cancel.cancel();

    let result = timeout(EVENT_GUARD, supervisor)
        .await
        .expect("supervisor should return on cancel")
        .expect("supervisor should not panic");
    assert!(result.is_ok(), "unexpected result: {result:?}");
}
