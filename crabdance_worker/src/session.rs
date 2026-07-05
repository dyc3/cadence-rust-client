//! Worker-side session support: the token bucket that bounds concurrent sessions
//! and the per-worker session environment.
//!
//! See [`crabdance_workflow::session`] for the workflow-facing API and the overall
//! mechanism. The session worker is enabled via
//! [`WorkerOptions::enable_session_worker`](crate::WorkerOptions::enable_session_worker);
//! when on, the worker registers two extra activity pollers (the creation task list
//! and the host-specific resource task list) and special-cases the internal
//! creation/completion activities (see the activity handler).
//!
//! The creation activity is **long-running**: it acquires a token, signals the
//! workflow with the resource task list, then heartbeats until the session is
//! completed (Go's `sessionCreationActivity`). Completion is delivered in-worker
//! through the per-session channel registered here (Go's `doneChanMap`), and the
//! token is held by an RAII [`SessionTokenGuard`] so it is released whichever way
//! the creation activity ends — completion, cancellation, heartbeat loss, or drop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{watch, Semaphore};

use crabdance_workflow::resource_specific_tasklist;

/// Default heartbeat timeout applied to the creation activity when the task
/// carries none (Go's `defaultSessionHeartbeatTimeout`).
pub const DEFAULT_SESSION_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);

/// Upper bound on the creation activity's heartbeat interval (Go's
/// `maxSessionHeartbeatInterval`).
pub const MAX_SESSION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// The interval the session-creation activity heartbeats on: a third of its
/// heartbeat timeout, capped at [`MAX_SESSION_HEARTBEAT_INTERVAL`] (Go's
/// `sessionCreationActivity` interval derivation).
pub fn session_heartbeat_interval(heartbeat_timeout: Duration) -> Duration {
    let timeout = if heartbeat_timeout.is_zero() {
        DEFAULT_SESSION_HEARTBEAT_TIMEOUT
    } else {
        heartbeat_timeout
    };
    (timeout / 3).min(MAX_SESSION_HEARTBEAT_INTERVAL)
}

/// Bounds the number of concurrently-running sessions on a worker. Each
/// `create_session` consumes a token (held until the creation activity ends), so
/// once the bucket is empty further session creation fails with "too many
/// outstanding sessions" — Go's `sessionTokenBucket`.
pub struct SessionTokenBucket {
    sem: Semaphore,
    max: usize,
}

impl SessionTokenBucket {
    pub fn new(max: usize) -> Self {
        Self {
            sem: Semaphore::new(max),
            max,
        }
    }

    /// Take a token without blocking. Returns `false` if the bucket is empty.
    pub fn try_acquire(&self) -> bool {
        match self.sem.try_acquire() {
            Ok(permit) => {
                // Hold the token until an explicit `release` (when the session's
                // creation activity ends).
                permit.forget();
                true
            }
            Err(_) => false,
        }
    }

    /// Return a token to the bucket (never exceeds the configured maximum).
    pub fn release(&self) {
        if self.sem.available_permits() < self.max {
            self.sem.add_permits(1);
        }
    }

    /// Currently-available tokens.
    pub fn available(&self) -> usize {
        self.sem.available_permits()
    }
}

/// A session currently holding a token: its completion channel and the attempt
/// generation that owns the token (a retried creation attempt supersedes the
/// previous one without taking a second token).
struct ActiveSession {
    generation: u64,
    done_tx: watch::Sender<bool>,
}

/// Per-worker session state: the resource it owns, the host-specific task list its
/// sessions pin to, and the concurrency token bucket (Go's `sessionEnvironment`).
pub struct SessionEnvironment {
    pub resource_id: String,
    pub host: String,
    pub resource_tasklist: String,
    bucket: SessionTokenBucket,
    /// Sessions currently holding a token, keyed by session id (Go's
    /// `doneChanMap` merged with the token accounting).
    active_sessions: Mutex<HashMap<String, ActiveSession>>,
}

/// What [`SessionEnvironment::create_session`] hands the creation activity: the
/// RAII token guard and the receiver signalled when the session is completed.
pub struct SessionRegistration {
    /// Releases the session's token when dropped (whichever way the creation
    /// activity ends), unless a newer attempt has superseded this one.
    pub token: SessionTokenGuard,
    /// Fires `true` when the completion activity runs for this session (Go's
    /// per-session `doneCh`); errors when a newer creation attempt superseded
    /// this registration.
    pub done: watch::Receiver<bool>,
}

/// RAII holder of a session's concurrency token: dropping it releases the token
/// back to the bucket — so a creation activity that fails, is cancelled, or is
/// dropped mid-flight cannot leak its slot. Release is generation-checked, so a
/// stale attempt's guard cannot release the token now owned by a retry.
pub struct SessionTokenGuard {
    env: Arc<SessionEnvironment>,
    session_id: String,
    generation: u64,
}

impl Drop for SessionTokenGuard {
    fn drop(&mut self) {
        self.env.release(&self.session_id, self.generation);
    }
}

impl SessionEnvironment {
    pub fn new(resource_id: impl Into<String>, max_sessions: usize) -> Arc<Self> {
        let resource_id = resource_id.into();
        let host = hostname();
        let resource_tasklist = resource_specific_tasklist(&resource_id, &host);
        Arc::new(Self {
            resource_id,
            host,
            resource_tasklist,
            bucket: SessionTokenBucket::new(max_sessions),
            active_sessions: Mutex::new(HashMap::new()),
        })
    }

    /// Acquire a token and register the completion channel for `session_id`
    /// (Go's `sessionEnvironmentImpl.CreateSession`). Returns `None` when the
    /// bucket is empty ("too many outstanding sessions").
    ///
    /// A session id that already holds a token — a Cadence retry of the creation
    /// activity whose previous attempt is winding down — is *superseded*: the
    /// token is reused (not double-acquired), the old attempt's `done` channel
    /// errors so its loop exits, and the old guard's release becomes a no-op.
    pub fn create_session(self: &Arc<Self>, session_id: &str) -> Option<SessionRegistration> {
        let mut active = self.active_sessions.lock().unwrap();
        let generation = match active.get(session_id) {
            Some(existing) => existing.generation + 1,
            None => {
                if !self.bucket.try_acquire() {
                    return None;
                }
                0
            }
        };
        let (done_tx, done_rx) = watch::channel(false);
        active.insert(
            session_id.to_string(),
            ActiveSession {
                generation,
                done_tx,
            },
        );
        Some(SessionRegistration {
            token: SessionTokenGuard {
                env: self.clone(),
                session_id: session_id.to_string(),
                generation,
            },
            done: done_rx,
        })
    }

    /// Notify the session's (long-running) creation activity that the session is
    /// completed (Go's `sessionEnvironmentImpl.CompleteSession` closing the done
    /// channel). The creation activity then finishes and its guard releases the
    /// token. A no-op for unknown session ids.
    pub fn complete_session(&self, session_id: &str) {
        let active = self.active_sessions.lock().unwrap();
        if let Some(session) = active.get(session_id) {
            let _ = session.done_tx.send(true);
        }
    }

    /// Release `session_id`'s token if `generation` still owns it. Idempotent:
    /// the entry is removed on the first matching release, and stale generations
    /// (superseded attempts) are no-ops.
    fn release(&self, session_id: &str, generation: u64) {
        let mut active = self.active_sessions.lock().unwrap();
        if active
            .get(session_id)
            .is_some_and(|s| s.generation == generation)
        {
            active.remove(session_id);
            self.bucket.release();
        }
    }

    /// Currently-available session tokens.
    pub fn available_tokens(&self) -> usize {
        self.bucket.available()
    }
}

/// The worker's host name, used to build the resource-specific task list.
pub fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_token_bucket_bounds_concurrency() {
        let bucket = SessionTokenBucket::new(2);
        assert!(bucket.try_acquire());
        assert!(bucket.try_acquire());
        assert!(!bucket.try_acquire(), "third session exceeds the bound");
        assert_eq!(bucket.available(), 0);

        bucket.release();
        assert_eq!(bucket.available(), 1);
        assert!(bucket.try_acquire());
        assert!(!bucket.try_acquire());
    }

    #[test]
    fn test_release_never_exceeds_max() {
        let bucket = SessionTokenBucket::new(1);
        bucket.release();
        bucket.release();
        assert_eq!(bucket.available(), 1, "release must not grow past max");
    }

    #[test]
    fn test_resource_tasklist_is_host_specific() {
        let env = SessionEnvironment::new("gpu-0", 4);
        assert_eq!(env.resource_tasklist, format!("gpu-0@{}", env.host));
        assert_eq!(env.available_tokens(), 4);
    }

    #[test]
    fn test_create_session_bounds_concurrency() {
        let env = SessionEnvironment::new("res", 2);
        let s1 = env.create_session("s1").expect("first session fits");
        let _s2 = env.create_session("s2").expect("second session fits");
        assert!(
            env.create_session("s3").is_none(),
            "bucket is full: too many outstanding sessions"
        );

        // Worker-death / token-reclaim path: the creation activity ending for any
        // reason drops its guard, which returns the token.
        drop(s1);
        assert_eq!(env.available_tokens(), 1);
        assert!(env.create_session("s3").is_some());
    }

    #[test]
    fn test_complete_session_notifies_done_channel() {
        let env = SessionEnvironment::new("res", 1);
        let registration = env.create_session("s1").expect("session fits");

        assert!(!*registration.done.borrow(), "not completed yet");
        env.complete_session("s1");
        assert!(
            *registration.done.borrow(),
            "completion must reach the creation activity's done channel"
        );

        // Completing an unknown session is a no-op.
        env.complete_session("nope");

        // The token is only returned when the creation activity ends (guard drop).
        assert_eq!(env.available_tokens(), 0);
        drop(registration);
        assert_eq!(env.available_tokens(), 1);
    }

    #[test]
    fn test_retried_creation_supersedes_previous_attempt_without_double_acquire() {
        let env = SessionEnvironment::new("res", 1);
        let first = env.create_session("s1").expect("first attempt fits");
        assert_eq!(env.available_tokens(), 0);

        // A retry of the same session id reuses the token instead of failing or
        // double-acquiring...
        let second = env
            .create_session("s1")
            .expect("retry reuses the session's token");
        assert_eq!(env.available_tokens(), 0);

        // ...and supersedes the first attempt: its done channel errors.
        assert!(
            first.done.has_changed().is_err(),
            "superseded attempt's done channel must error"
        );

        // The stale guard cannot release the token now owned by the retry.
        drop(first);
        assert_eq!(env.available_tokens(), 0);

        // The owning attempt's guard releases it.
        drop(second);
        assert_eq!(env.available_tokens(), 1);
    }

    #[test]
    fn test_session_heartbeat_interval_derivation() {
        // A third of the heartbeat timeout...
        assert_eq!(
            session_heartbeat_interval(Duration::from_secs(9)),
            Duration::from_secs(3)
        );
        // ...capped at the maximum interval...
        assert_eq!(
            session_heartbeat_interval(Duration::from_secs(60)),
            MAX_SESSION_HEARTBEAT_INTERVAL
        );
        // ...defaulting the timeout when the task carries none.
        assert_eq!(
            session_heartbeat_interval(Duration::ZERO),
            DEFAULT_SESSION_HEARTBEAT_TIMEOUT / 3
        );
    }
}
