use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

fn transport(streams: u32) -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    let mut acks = quinn::AckFrequencyConfig::default();
    acks.max_ack_delay(Some(Duration::from_millis(1)))
        .reordering_threshold(1u32.into());
    config
        .ack_frequency_config(Some(acks))
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(streams.into())
        .datagram_receive_buffer_size(None)
        .max_idle_timeout(Some(Duration::from_secs(45).try_into().unwrap()));
    if streams == 0 {
        config.keep_alive_interval(Some(Duration::from_secs(15)));
    }
    Arc::new(config)
}

pub(super) fn server(service: &sshake::Service) -> Result<quinn::ServerConfig> {
    let mut server = sshake::quic::server_config(service)?;
    server
        // One control stream in addition to all live application streams.
        .transport_config(transport(super::handoff::MAX_STREAMS + 1))
        .max_incoming(32);
    Ok(server)
}

pub(super) fn client(identity: &sshake::Client) -> Result<quinn::ClientConfig> {
    let mut client = sshake::quic::client_config(identity)?;
    client.transport_config(transport(0));
    Ok(client)
}
