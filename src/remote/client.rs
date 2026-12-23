//! Process-owned remote connections. Only establishment is serialized; a slow
//! snapshot or a credential prompt must never hold the destination list lock.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::attachments::{Selection, connection::AttachError};
use super::{Connection, prompt::Prompt, quic, ssh};

pub(super) enum Route {
    Native(quic::Connected),
    Bridge(Arc<ssh::Session>),
}

impl Route {
    fn alive(&self) -> bool {
        match self {
            Self::Native(peer) => peer.alive(),
            Self::Bridge(session) => session.connected(),
        }
    }

    fn establish(
        session: Arc<ssh::Session>,
        identity: quic::identity::Identity,
        prompt: Prompt,
    ) -> Result<Self, AttachError> {
        let (address, server) = match session.bootstrap(&identity.token(), prompt) {
            Ok(reply) => reply,
            Err(error) => {
                if let Some(failure) = error.downcast_ref::<AttachError>() {
                    return Err(failure.clone());
                }
                // Older services can still speak the SSH bridge protocol.
                if session.connected() {
                    return Ok(Self::Bridge(session));
                }
                return Err(AttachError::Closed);
            }
        };
        let connected = quic::identity::decode(&server)
            .and_then(|pin| quic::Client::new(&address, identity, pin).connect());
        Ok(match connected {
            Ok(peer) => Self::Native(peer),
            Err(_) => Self::Bridge(session),
        })
    }
}

type Attempt = OnceLock<Result<Arc<Route>, AttachError>>;

struct Destination {
    target: Arc<ssh::Target>,
    token: String,
    attempt: Arc<Attempt>,
}

static CLIENTS: Mutex<Vec<Destination>> = Mutex::new(Vec::new());

pub(crate) fn shutdown() {
    for entry in std::mem::take(&mut *CLIENTS.lock().unwrap()) {
        if let Some(Ok(route)) = entry.attempt.get()
            && let Route::Native(peer) = route.as_ref()
        {
            peer.close();
        }
    }
}

fn acquire(target: &Arc<ssh::Target>, token: String) -> Arc<Attempt> {
    let mut clients = CLIENTS.lock().unwrap();
    clients.retain(|entry| {
        entry
            .attempt
            .get()
            .is_none_or(|result| result.as_ref().is_ok_and(|route| route.alive()))
    });
    if let Some(entry) = clients
        .iter()
        .find(|entry| entry.target == *target && entry.token == token)
    {
        return entry.attempt.clone();
    }
    let attempt = Arc::new(Attempt::new());
    clients.push(Destination {
        target: target.clone(),
        token,
        attempt: attempt.clone(),
    });
    attempt
}

pub(super) fn connect(
    session: Arc<ssh::Session>,
    identity: quic::identity::Identity,
    prompt: Prompt,
) -> Result<Arc<Route>, AttachError> {
    acquire(&session.target, identity.token())
        .get_or_init(|| Route::establish(session, identity, prompt).map(Arc::new))
        .clone()
}

pub(super) fn attach(
    host: &str,
    selection: Selection,
    prompt: Prompt,
    start: Instant,
    timeout: Duration,
    state: &super::attachments::state::State,
) -> Result<Connection> {
    let session = ssh::Session::resolve(host)?;
    let identity = quic::Store::local()?.identity()?;
    let route = connect(session, identity, prompt.clone())?;
    // From here on, failure may mean a lost reply to an accepted creation.
    // Never replay an attachment over the other transport.
    match route.as_ref() {
        Route::Native(peer) => {
            let mut state = state.clone();
            state.resumable = true;
            let transport = peer.attach(selection, &state.frame()?)?;
            Connection::handshake(transport, timeout.saturating_sub(start.elapsed()))
        }
        Route::Bridge(session) => {
            let frame = state.frame()?;
            let transport = session.attach(selection, prompt)?;
            Connection::ssh_handshake(transport, &frame, timeout.saturating_sub(start.elapsed()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_attempt_is_shared_then_retired() {
        let target = |user: &str| {
            Arc::new(ssh::Target {
                alias: "test".into(),
                host: "test.invalid".into(),
                port: 22,
                user: String::from(user),
                options: ssh2_config::SshConfig::default().query("test"),
                keys: vec![],
                known_hosts: Default::default(),
            })
        };
        let attempt = |user, token: &str| acquire(&target(user), token.to_owned());
        let first = attempt("one", "a");
        let waiter = attempt("one", "a");
        assert!(!Arc::ptr_eq(&first, &attempt("two", "a")));
        assert!(!Arc::ptr_eq(&first, &attempt("one", "b")));
        let _ = first.get_or_init(|| Err(AttachError::Authentication));
        assert!(matches!(
            waiter.get(),
            Some(Err(AttachError::Authentication))
        ));
        assert!(!Arc::ptr_eq(&first, &attempt("one", "a")));
    }
}
