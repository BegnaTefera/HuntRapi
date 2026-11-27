//! Login lockout — pure state transitions matching SPEC_INFRA §1.4.
//!
//! Python stores the state in the `users` row (`failed_login_attempts`,
//! `locked_until`), so this module deliberately has **no process-global memory state**.
//! The auth layer loads the row, calls these helpers, and persists the returned values.
//!
//! Rules:
//! * `MAX_FAILED_LOGINS = 5`, `LOCKOUT_MINUTES = 15`.
//! * wrong password → `failed_login_attempts += 1`; when it reaches the max,
//!   `locked_until = now + 15 min` **and the counter resets to 0**.
//! * a locked account is checked before password verification and gets the generic
//!   response (after `burn_password_check`).
//! * success clears both values.

use chrono::{DateTime, Duration, Utc};

/// Default lockout threshold (`MAX_FAILED_LOGINS`).
pub const DEFAULT_MAX_FAILED_LOGINS: i64 = 5;
/// Default lockout duration in minutes (`LOCKOUT_MINUTES`).
pub const DEFAULT_LOCKOUT_MINUTES: i64 = 15;

/// Generic 401 detail for every login failure (verbatim, SPEC_INFRA §1.4).
pub const GENERIC_LOGIN_ERROR: &str =
    "Invalid email or password, or the account is temporarily locked.";

/// The persisted subset of a user's login state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockoutState {
    /// `users.failed_login_attempts`.
    pub failed_login_attempts: i64,
    /// `users.locked_until` (nullable).
    pub locked_until: Option<DateTime<Utc>>,
    /// True only on the transition that applies the lock (handy for logging).
    pub just_locked: bool,
}

impl LockoutState {
    /// Fresh/unlocked state.
    pub const CLEARED: LockoutState = LockoutState {
        failed_login_attempts: 0,
        locked_until: None,
        just_locked: false,
    };

    /// Whether this state should reject login before checking the password.
    pub fn is_locked_at(&self, now: DateTime<Utc>) -> bool {
        is_locked(self.locked_until, now)
    }
}

/// `locked_until` set and strictly in the future.
///
/// Python compares `locked_until > now`; the equality boundary is not locked.
pub fn is_locked(locked_until: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    locked_until.is_some_and(|until| until > now)
}

/// Apply one failed password attempt.
///
/// If the account is already locked the state is returned unchanged (Python checks the
/// lock before verifying, and never extends a lock from a locked login). Otherwise the
/// counter increments; at `>= max_failed_logins` the lock is set for `lockout_minutes`
/// and the counter resets to 0.
pub fn apply_failed_login(
    failed_login_attempts: i64,
    locked_until: Option<DateTime<Utc>>,
    max_failed_logins: i64,
    lockout_minutes: i64,
    now: DateTime<Utc>,
) -> LockoutState {
    if is_locked(locked_until, now) {
        return LockoutState {
            failed_login_attempts,
            locked_until,
            just_locked: false,
        };
    }

    let attempts = failed_login_attempts.saturating_add(1);
    if attempts >= max_failed_logins {
        LockoutState {
            // SPEC: the counter resets when the lock is applied.
            failed_login_attempts: 0,
            locked_until: Some(now + Duration::minutes(lockout_minutes)),
            just_locked: true,
        }
    } else {
        LockoutState {
            failed_login_attempts: attempts,
            // A past `locked_until` is left untouched, as in Python (it is inert).
            locked_until,
            just_locked: false,
        }
    }
}

/// Successful login clears `failed_login_attempts` and `locked_until`.
pub fn on_login_success() -> LockoutState {
    LockoutState::CLEARED
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
    }

    #[test]
    fn locks_on_the_fifth_failure_for_fifteen_minutes() {
        let mut state = LockoutState::CLEARED;

        for attempt in 1..DEFAULT_MAX_FAILED_LOGINS {
            state = apply_failed_login(
                state.failed_login_attempts,
                state.locked_until,
                DEFAULT_MAX_FAILED_LOGINS,
                DEFAULT_LOCKOUT_MINUTES,
                now(),
            );
            assert_eq!(state.failed_login_attempts, attempt);
            assert!(state.locked_until.is_none());
            assert!(!state.just_locked);
        }

        state = apply_failed_login(
            state.failed_login_attempts,
            state.locked_until,
            DEFAULT_MAX_FAILED_LOGINS,
            DEFAULT_LOCKOUT_MINUTES,
            now(),
        );
        assert_eq!(state.failed_login_attempts, 0, "counter resets on lock");
        assert_eq!(state.locked_until, Some(now() + Duration::minutes(15)));
        assert!(state.just_locked);
        assert!(state.is_locked_at(now()));
    }

    #[test]
    fn lock_expires_and_success_clears_state() {
        let locked = apply_failed_login(4, None, 5, 15, now());
        assert!(locked.is_locked_at(now()));

        // Boundary: locked_until == now is not locked (Python `>`).
        assert!(!locked.is_locked_at(now() + Duration::minutes(15)));
        assert!(!locked.is_locked_at(now() + Duration::minutes(16)));

        // A locked account does not extend or increment on another failure.
        let again = apply_failed_login(
            locked.failed_login_attempts,
            locked.locked_until,
            5,
            15,
            now() + Duration::minutes(1),
        );
        assert_eq!(again.failed_login_attempts, 0);
        assert_eq!(again.locked_until, locked.locked_until);
        assert!(!again.just_locked);

        let cleared = on_login_success();
        assert_eq!(cleared, LockoutState::CLEARED);
        assert!(!cleared.is_locked_at(now()));
    }

    #[test]
    fn expired_lock_still_counts_new_failures() {
        let past = now() - Duration::minutes(20);
        let state = apply_failed_login(0, Some(past), 5, 15, now());
        assert_eq!(state.failed_login_attempts, 1);
        assert_eq!(state.locked_until, Some(past));
        assert!(!state.just_locked);
    }

    #[test]
    fn threshold_is_greater_or_equal_like_python() {
        let state = apply_failed_login(4, None, 5, 15, now());
        assert!(state.just_locked);

        // Threshold 1 locks immediately; non-positive thresholds behave like Python's
        // `attempts >= max` too.
        let immediate = apply_failed_login(0, None, 1, 15, now());
        assert!(immediate.just_locked);
    }
}
