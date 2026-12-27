//! Persistent terminal sessions and their remote transports.

pub mod attachments;
#[cfg(test)]
mod benchmark;
mod client;
#[cfg(feature = "tpm")]
pub(crate) mod device;
pub(crate) mod prompt;
pub(crate) mod quic;
pub(crate) mod ssh;
pub mod transfer;

mod transport;
pub use attachments::connection::Connection;
#[cfg(feature = "tpm")]
pub(crate) use client::logout;
pub(crate) use client::shutdown;

#[derive(Clone)]
pub(crate) enum Target {
    Ssh(String),
    Device(String),
}

impl Target {
    pub(crate) fn restore(host: String) -> Self {
        match host.strip_prefix("device:") {
            Some(name) => Self::Device(name.into()),
            None => Self::Ssh(host),
        }
    }

    pub(crate) fn destination(&self) -> String {
        match self {
            Self::Ssh(host) => host.clone(),
            Self::Device(name) => format!("device:{name}"),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_reconnect_cannot_become_an_ssh_alias() {
        let host = Target::Device("home".into()).destination();
        assert!(ssh::validate(&host).is_err());
        assert!(matches!(Target::restore(host), Target::Device(name) if name == "home"));
        assert!(matches!(Target::restore("home".into()), Target::Ssh(_)));
    }
}
