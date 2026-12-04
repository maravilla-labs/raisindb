// SPDX-License-Identifier: BSL-1.1
//
// RaisinDB - Git-like hierarchical multi model database

//! Password hashing OFF the async runtime.
//!
//! bcrypt at the default cost (12) is about 190 ms of CPU per hash or verify. Run inline in an async handler it
//! blocks the worker thread, and measured on a running server that froze EVERY request for the whole hash,
//! `/health` included: one sign-in = one ~190 ms stall for all clients, 2 sign-ins a second pushed the p95 of a
//! trivial read from 3 ms to 170-420 ms. (Likely why it is global and not one worker's problem: the blocked worker
//! can be the one that last drove the I/O reactor while the others stay parked.)
//!
//! So every password hash and verify on a request path goes through this module:
//! - [`hash_password`] / [`verify_password`]: the async forms, for code that hashes directly;
//! - [`off_runtime`]: runs a synchronous closure that hashes somewhere inside (the admin `AuthService` methods,
//!   the identity repository's sync `hash_password`) on tokio's blocking pool, returning exactly what the closure
//!   returns, so a call site keeps its error mapping and its control flow (and therefore its timing: nothing here
//!   returns earlier or later for an unknown user than the code it wraps).
//!
//! The synchronous [`crate::strategies::LocalStrategy`] functions stay for code that is already on a blocking
//! thread (startup, tests). The regression guard is the test `inline_hashing_guard` below.

use crate::strategies::LocalStrategy;

/// Run `f` on tokio's blocking pool and return its result unchanged. A panic inside `f` is resumed here, as if
/// `f` had run inline.
///
/// Must be called from inside a tokio runtime (every request path is).
pub async fn off_runtime<F, T>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(value) => value,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // Cancellation only happens when the runtime shuts down.
        Err(e) => panic!("password task did not complete: {e}"),
    }
}

/// bcrypt-hash `password` (default cost) on the blocking pool.
pub async fn hash_password(password: &str) -> Result<String, raisin_error::Error> {
    let password = password.to_owned();
    off_runtime(move || LocalStrategy::hash_password(&password)).await
}

/// Verify `password` against a bcrypt `hash` on the blocking pool. `false` for a malformed hash, like
/// [`LocalStrategy::verify_password`].
pub async fn verify_password(password: &str, hash: &str) -> bool {
    let (password, hash) = (password.to_owned(), hash.to_owned());
    off_runtime(move || LocalStrategy::verify_password(&password, &hash)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Count how often a 1 ms ticker task gets to run while `work` is awaited on a CURRENT-THREAD runtime: the
    /// strictest runtime there is, where an inline hash stops every other task cold.
    fn ticks_during<Fut: std::future::Future<Output = ()>>(work: impl FnOnce() -> Fut) -> usize {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let ticks = Arc::new(AtomicUsize::new(0));
            let t = ticks.clone();
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    t.fetch_add(1, Ordering::Relaxed);
                }
            });
            // Let the ticker start before the work begins.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let before = ticks.load(Ordering::Relaxed);
            work().await;
            let during = ticks.load(Ordering::Relaxed) - before;
            ticker.abort();
            during
        })
    }

    #[test]
    fn hashing_and_verifying_leave_the_runtime_free() {
        let hash = LocalStrategy::hash_password("CorrectHorse1!").expect("hash");

        // The async forms: other tasks keep running while bcrypt works (a hash is ~190 ms in release, more in debug).
        let during_hash = ticks_during(|| async {
            hash_password("CorrectHorse1!").await.expect("hash");
        });
        let h = hash.clone();
        let during_verify = ticks_during(|| async move {
            assert!(verify_password("CorrectHorse1!", &h).await);
            assert!(!verify_password("wrong", &h).await);
        });
        assert!(
            during_hash >= 20,
            "the runtime stalled while hashing: {during_hash} ticks"
        );
        assert!(
            during_verify >= 20,
            "the runtime stalled while verifying: {during_verify} ticks"
        );

        // The control: the same work INLINE gives the ticker no turn at all. If this ever passes with ticks, the
        // probe above proves nothing.
        let h = hash.clone();
        let inline = ticks_during(|| async move {
            assert!(LocalStrategy::verify_password("CorrectHorse1!", &h));
        });
        assert_eq!(
            inline, 0,
            "an inline verify must block a current-thread runtime"
        );
    }

    #[test]
    fn off_runtime_returns_the_closure_result_and_resumes_its_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let v: Result<u8, String> = rt.block_on(off_runtime(|| Err("kept".to_string())));
        assert_eq!(v, Err("kept".to_string()));
        let caught = std::panic::catch_unwind(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            rt.block_on(off_runtime(|| -> u8 { panic!("inside") }))
        });
        assert!(caught.is_err());
    }

    /// The regression guard: no request-path source file hashes or verifies a password inline. Every call of the
    /// synchronous hashing functions in these crates must be inside `off_runtime(` (tests excepted). A new handler
    /// that calls `LocalStrategy::verify_password(...)` directly fails here.
    #[test]
    fn inline_hashing_guard() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let dirs = [
            "raisin-transport-http/src",
            "raisin-transport-ws/src",
            "raisin-server/src",
            "raisin-functions/src",
            "raisin-rocksdb/src/repositories",
        ];
        // Synchronous hashing entry points (each costs a full bcrypt round). The admin `AuthService` methods that
        // hash are async; their `*_blocking` forms are for code already on a blocking thread.
        let needles = [
            "LocalStrategy::hash_password(",
            "LocalStrategy::verify_password(",
            "AuthService::hash_password(",
            "AuthService::verify_password(",
            "bcrypt::hash(",
            "bcrypt::verify(",
            "authenticate_blocking(",
            "change_password_blocking(",
            "create_user_blocking(",
            "create_superadmin_blocking(",
            "create_superadmin_with_password_blocking(",
        ];
        // Files allowed to call them inline (none today).
        let allowed: [&str; 0] = [];
        let mut offenders = Vec::new();
        for dir in dirs {
            let mut stack = vec![root.join(dir)];
            while let Some(p) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&p) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    let rel = path
                        .strip_prefix(&root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if path.extension().and_then(|e| e.to_str()) != Some("rs")
                        || name.starts_with("test")
                        || rel.contains("/tests/")
                        || allowed.contains(&rel.as_str())
                    {
                        continue;
                    }
                    let Ok(src) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    // Ignore everything after a `#[cfg(test)]` module marker: unit tests may hash inline.
                    let src = src.split("#[cfg(test)]").next().unwrap_or("");
                    for needle in needles {
                        let mut from = 0;
                        while let Some(i) = src[from..].find(needle) {
                            let at = from + i;
                            // Inside an `off_runtime(` closure that opens at most a few lines above.
                            let mut start = at.saturating_sub(400);
                            while !src.is_char_boundary(start) {
                                start -= 1;
                            }
                            let window = &src[start..at];
                            if !window.contains("off_runtime(") {
                                let line = src[..at].lines().count() + 1;
                                offenders.push(format!("{rel}:{line}: {needle}"));
                            }
                            from = at + needle.len();
                        }
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "password hashing on the async runtime (wrap it in raisin_auth::password::off_runtime, \
             or use raisin_auth::password::{{hash_password, verify_password}}):\n{}",
            offenders.join("\n")
        );
    }
}
