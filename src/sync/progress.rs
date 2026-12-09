use std::future::Future;
use std::sync::Arc;

pub type ProgressFn = Arc<dyn Fn(&str) + Send + Sync>;

tokio::task_local! {
    static PROGRESS: ProgressFn;
}

/// Runs `fut` with `cb` installed as the task-local progress sink.
pub async fn with_progress<F: Future>(cb: ProgressFn, fut: F) -> F::Output {
    PROGRESS.scope(cb, fut).await
}

/// Runs `fut` printing progress milestones to `stderr` (never `stdout`).
pub async fn with_stderr_progress<F: Future>(fut: F) -> F::Output {
    with_progress(Arc::new(|msg| eprintln!("{msg}")), fut).await
}

/// Emits a progress milestone to the active scope, or does nothing when none is active.
pub fn report(msg: &str) {
    let _ = PROGRESS.try_with(|cb| cb(msg));
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[tokio::test]
    async fn progress_reports_inside_scope_and_is_noop_outside() {
        report("a");

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let cb: ProgressFn = Arc::new(move |msg| {
            seen_cb.lock().unwrap().push(msg.to_string());
        });

        let out = with_progress(cb, async {
            report("first");
            tokio::task::yield_now().await;
            report("second");
            42
        })
        .await;

        assert_eq!(out, 42);
        report("after");
        assert_eq!(&*seen.lock().unwrap(), &["first".to_string(), "second".to_string()]);
    }
}
