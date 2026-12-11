use std::future::Future;
use std::sync::OnceLock;

static TOKIO_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Returns the shared global multi-threaded Tokio runtime.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    TOKIO_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("stitch-review-tokio")
            .build()
            .expect("failed to build stitch-review Tokio runtime")
    })
}

/// Spawns a future onto the global Tokio runtime and awaits its result from any executor.
pub fn spawn_tokio<F, T>(fut: F) -> impl Future<Output = T> + Send
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    runtime().spawn(async move {
        let res = fut.await;
        let _ = tx.send(res);
    });
    async move {
        rx.await
            .expect("Tokio task dropped before sending result back to caller")
    }
}
