//! Test-only assertion and environment helpers.
//!
//! `unwrap`/`expect` are banned in tests as well as production code, so tests
//! use these helpers to fail fast with a diagnostic instead.

use std::ffi::{OsStr, OsString};
use std::fmt::Debug;

/// Abort the test with a diagnostic message.
#[track_caller]
pub fn fail(message: &str) -> ! {
    assert!(message.is_empty(), "test expectation failed: {message}");
    std::process::abort()
}

/// Extract the success value from a `Result` or `Option`, aborting on failure.
pub trait Must<T> {
    fn must(self) -> T;
    fn must_with(self, context: &str) -> T;
}

impl<T, E: Debug> Must<T> for Result<T, E> {
    #[track_caller]
    fn must(self) -> T {
        self.unwrap_or_else(|error| fail(&format!("expected Ok, got Err({error:?})")))
    }

    #[track_caller]
    fn must_with(self, context: &str) -> T {
        self.unwrap_or_else(|error| fail(&format!("{context}: expected Ok, got Err({error:?})")))
    }
}

impl<T> Must<T> for Option<T> {
    #[track_caller]
    fn must(self) -> T {
        self.unwrap_or_else(|| fail("expected Some, got None"))
    }

    #[track_caller]
    fn must_with(self, context: &str) -> T {
        self.unwrap_or_else(|| fail(&format!("{context}: expected Some, got None")))
    }
}

/// Extract the error value from a `Result`, aborting if it is `Ok`.
pub trait MustErr<E> {
    fn must_err(self) -> E;
    fn must_err_with(self, context: &str) -> E;
}

impl<T: Debug, E> MustErr<E> for Result<T, E> {
    #[track_caller]
    fn must_err(self) -> E {
        match self {
            Ok(value) => fail(&format!("expected Err, got Ok({value:?})")),
            Err(error) => error,
        }
    }

    #[track_caller]
    fn must_err_with(self, context: &str) -> E {
        match self {
            Ok(value) => fail(&format!("{context}: expected Err, got Ok({value:?})")),
            Err(error) => error,
        }
    }
}

#[allow(
    unsafe_code,
    reason = "test-only process environment mutation; callers serialize access with their per-module ENV_LOCK"
)]
fn mutate_env(key: &str, value: Option<&OsStr>) {
    // SAFETY: callers hold the module's ENV_LOCK so no test reads or writes
    // the process environment concurrently.
    unsafe {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

/// Set a process environment variable (test-only).
pub fn set_env(key: &str, value: impl AsRef<OsStr>) {
    mutate_env(key, Some(value.as_ref()));
}

/// Remove a process environment variable (test-only).
pub fn remove_env(key: &str) {
    mutate_env(key, None);
}

/// Restore a process environment variable to a previously captured value.
pub fn restore_env(key: &str, previous: Option<OsString>) {
    match previous {
        Some(value) => mutate_env(key, Some(&value)),
        None => mutate_env(key, None),
    }
}
