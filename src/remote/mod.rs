//! Persistent terminal sessions and their remote transports.

pub mod attachments;
pub(crate) mod prompt;
pub(crate) mod quic;
pub(crate) mod ssh;

mod transport;
pub use attachments::connection::Connection;

#[derive(Clone)]
pub(crate) enum Target {
    Ssh(String),
    // Reachable internally once SSH bootstrap hands off to QUIC.
    #[allow(dead_code)]
    Quic(String),
}

// Only initialized on the first native connection or embedded SSH login.
// Synchronous terminal workers never drive the network executor.
fn runtime() -> anyhow::Result<&'static tokio::runtime::Runtime> {
    use std::sync::OnceLock;
    use tokio::runtime::{Builder, Runtime};
    static RUNTIME: OnceLock<std::io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("teal-remote")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|err| anyhow::anyhow!("cannot start remote runtime: {err}"))
}
