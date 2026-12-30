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

    fn establish(session: Arc<ssh::Session>, prompt: Prompt) -> Result<Self, AttachError> {
        let pending = sshake::Pending::new().map_err(|_| AttachError::Authentication)?;
        let token = quic::bootstrap::encode("pair", pending.request());
        let (address, server) = match session.bootstrap(&token, prompt) {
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
        let connected = quic::bootstrap::response(&server).and_then(|(lifetime, data)| {
            let peer = quic::Client::new(&address, pending.finish_over_ssh(&data)?).connect()?;
            if let Some(lifetime) = lifetime {
                peer.schedule_renewal(quic::Renewal::Ssh(session.target.clone()), lifetime)?;
            }
            Ok(peer)
        });
        Ok(match connected {
            Ok(peer) => Self::Native(peer),
            Err(_) => Self::Bridge(session),
        })
    }
}

type Attempt = OnceLock<Result<Arc<Route>, AttachError>>;

#[derive(PartialEq)]
enum Profile {
    Ssh(Arc<ssh::Target>),
    Device(Arc<super::device::Profile>),
}

struct Destination {
    target: Profile,
    attempt: Arc<Attempt>,
}

static CLIENTS: Mutex<Vec<Destination>> = Mutex::new(Vec::new());

pub(crate) fn logout(name: &str) -> Result<()> {
    let routes: Vec<_> = CLIENTS
        .lock()
        .unwrap()
        .iter()
        .filter_map(|entry| {
            if let Profile::Device(profile) = &entry.target
                && profile.name == name
                && let Some(Ok(route)) = entry.attempt.get()
            {
                return Some(route.clone());
            }
            None
        })
        .collect();
    anyhow::ensure!(!routes.is_empty(), "no active device connection");
    for route in routes {
        if let Route::Native(peer) = route.as_ref() {
            peer.close();
        }
    }
    Ok(())
}

pub(crate) fn shutdown() {
    for entry in std::mem::take(&mut *CLIENTS.lock().unwrap()) {
        if let Some(Ok(route)) = entry.attempt.get()
            && let Route::Native(peer) = route.as_ref()
        {
            peer.close();
        }
    }
}

pub(crate) fn check_connected(name: &str) -> Option<Result<()>> {
    let saved = super::device::Profile::load(name).ok()?;
    let route = {
        let clients = CLIENTS.lock().unwrap();
        clients.iter().find_map(|entry| {
            let Profile::Device(profile) = &entry.target else {
                return None;
            };
            if **profile != saved {
                return None;
            }
            let route = entry.attempt.get()?.as_ref().ok()?;
            let Route::Native(peer) = route.as_ref() else {
                return None;
            };
            peer.alive().then(|| route.clone())
        })?
    };
    let Route::Native(peer) = route.as_ref() else {
        return None;
    };
    // Leave time for the local control reply within its two-second deadline.
    Some(peer.check_with_timeout(Duration::from_secs(1)))
}

fn acquire(target: Profile) -> Arc<Attempt> {
    let mut clients = CLIENTS.lock().unwrap();
    clients.retain(|entry| {
        entry
            .attempt
            .get()
            .is_none_or(|result| result.as_ref().is_ok_and(|route| route.alive()))
    });
    if let Some(entry) = clients.iter().find(|entry| entry.target == target) {
        return entry.attempt.clone();
    }
    let attempt = Arc::new(Attempt::new());
    clients.push(Destination {
        target,
        attempt: attempt.clone(),
    });
    attempt
}

pub(super) fn connect(
    session: Arc<ssh::Session>,
    prompt: Prompt,
) -> Result<Arc<Route>, AttachError> {
    acquire(Profile::Ssh(session.target.clone()))
        .get_or_init(|| Route::establish(session, prompt).map(Arc::new))
        .clone()
}

pub(super) fn attach_device(
    name: &str,
    selection: Selection,
    start: Instant,
    timeout: Duration,
    state: &super::attachments::state::State,
) -> Result<Connection> {
    let profile = Arc::new(super::device::Profile::load(name).map_err(|_| AttachError::Device)?);
    let route = acquire(Profile::Device(profile.clone()))
        .get_or_init(|| {
            profile
                .connect()
                .map(|peer| Arc::new(Route::Native(peer)))
                .map_err(|error| {
                    warn!("device login failed: {error:#}");
                    device_error(&error)
                })
        })
        .clone()?;
    let Route::Native(peer) = route.as_ref() else {
        anyhow::bail!("invalid device route")
    };
    attach_quic(peer, selection, start, timeout, state)
}

fn device_error(error: &anyhow::Error) -> AttachError {
    match error.downcast_ref::<super::device::AccessError>() {
        Some(super::device::AccessError::Suspended) => AttachError::Suspended,
        Some(super::device::AccessError::Retired) => AttachError::Retired,
        Some(super::device::AccessError::Unknown) => AttachError::Unknown,
        None => AttachError::Device,
    }
}

fn attach_quic(
    peer: &quic::Connected,
    selection: Selection,
    start: Instant,
    timeout: Duration,
    state: &super::attachments::state::State,
) -> Result<Connection> {
    let mut state = state.clone();
    state.resumable = true;
    let transport = peer.attach(selection, &state.frame()?)?;
    Connection::handshake(transport, timeout.saturating_sub(start.elapsed()))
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
    let route = connect(session, prompt.clone())?;
    // From here on, failure may mean a lost reply to an accepted creation.
    // Never replay an attachment over the other transport.
    match route.as_ref() {
        Route::Native(peer) => attach_quic(peer, selection, start, timeout, state),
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
    fn checking_unknown_device_has_no_existing_connection() {
        assert!(check_connected("not-connected").is_none());
    }

    #[test]
    fn device_access_errors_are_actionable() {
        use super::super::device::AccessError;
        for (access, expected) in [
            (AccessError::Suspended, AttachError::Suspended),
            (AccessError::Retired, AttachError::Retired),
            (AccessError::Unknown, AttachError::Unknown),
        ] {
            let error = anyhow::Error::new(access).context("login failed");
            assert_eq!(device_error(&error), expected);
        }
        assert_eq!(
            device_error(&anyhow::anyhow!("transport failed")),
            AttachError::Device
        );
    }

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
        let attempt = |user| acquire(Profile::Ssh(target(user)));
        let first = attempt("one");
        let waiter = attempt("one");
        assert!(!Arc::ptr_eq(&first, &attempt("two")));
        let _ = first.get_or_init(|| Err(AttachError::Authentication));
        assert!(matches!(
            waiter.get(),
            Some(Err(AttachError::Authentication))
        ));
        assert!(!Arc::ptr_eq(&first, &attempt("one")));
    }
}
