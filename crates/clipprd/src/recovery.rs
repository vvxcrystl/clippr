use std::{future::Future, sync::Arc, time::Duration};

use tokio::sync::{Mutex, OwnedMutexGuard};

pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum SetupError {
    Capture {
        error: anyhow::Error,
        hardware: bool,
    },
    Unresponsive(&'static str),
}

pub fn run(future: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(future);
    // Native calls cannot be cancelled. Tokio's default shutdown waits forever
    // for them; bounded shutdown lets systemd restart the recorder instead.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

/// Native state changes cannot be cancelled. Keep their lifecycle guard in the
/// worker, even if its caller is aborted, so retries cannot open a second encoder.
/// A wedged worker requires a supervised process restart, not another thread.
pub async fn capture_guard(
    lifecycle: Arc<Mutex<()>>,
    timeout: Duration,
) -> Result<OwnedMutexGuard<()>, SetupError> {
    tokio::time::timeout(timeout, lifecycle.lock_owned())
        .await
        .map_err(|_| SetupError::Unresponsive("previous capture did not stop"))
}

pub async fn media_worker<T: Send + 'static>(
    guard: OwnedMutexGuard<()>,
    timeout: Duration,
    work: impl FnOnce(OwnedMutexGuard<()>) -> Result<T, SetupError> + Send + 'static,
) -> Result<T, SetupError> {
    tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || work(guard)))
        .await
        .map_err(|_| SetupError::Unresponsive("capture startup did not return"))?
        .map_err(|error| SetupError::Capture {
            error: anyhow::anyhow!("capture worker failed: {error}"),
            hardware: false,
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_exit_is_bounded_even_with_a_blocked_native_worker() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let result = run(async move {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                blocked.recv_timeout(Duration::from_secs(10))
            });
            started_rx.await?;
            anyhow::bail!("restart required")
        });
        let elapsed = started.elapsed();
        let _ = release.send(());
        assert!(result.is_err());
        assert!(
            elapsed < Duration::from_secs(4),
            "shutdown took {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_native_startup_times_out_without_releasing_its_guard() {
        let lifecycle = Arc::new(Mutex::new(()));
        let guard = lifecycle.clone().lock_owned().await;
        let (release, blocked) = std::sync::mpsc::channel();
        let result = media_worker(guard, Duration::from_millis(50), move |_guard| {
            let _ = blocked.recv_timeout(Duration::from_secs(2));
            Ok(())
        })
        .await;
        let still_owned = lifecycle.try_lock().is_err();
        let _ = release.send(());
        assert!(matches!(
            result,
            Err(SetupError::Unresponsive("capture startup did not return"))
        ));
        assert!(still_owned);
        let _guard = tokio::time::timeout(Duration::from_secs(2), lifecycle.lock())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_teardown_never_starts_another_encoder() {
        let lifecycle = Arc::new(Mutex::new(()));
        let _guard = lifecycle.lock().await;
        let result = capture_guard(lifecycle.clone(), Duration::from_millis(10)).await;
        assert!(matches!(
            result,
            Err(SetupError::Unresponsive("previous capture did not stop"))
        ));
    }
}
