//! User authentication. Passwords are never command arguments or SSH channel data.

use anyhow::{Context, Result, bail};
use russh::MethodKind;
use russh::client::{AuthResult, Handle, KeyboardInteractiveAuthResponse as Challenge};
use russh::keys::{self, PrivateKeyWithHashAlg, agent::client::AgentClient};
use ssh2_config::PubkeyAuthentication;
use zeroize::Zeroizing;

use super::{AttachError, target::Target, trust::Verify};

#[derive(Clone)]
pub(super) struct Prompt;

impl Prompt {
    pub async fn ask(&self, message: String) -> Result<Zeroizing<String>> {
        let text: String = message
            .chars()
            .filter(|c| !c.is_control())
            .take(1024)
            .collect();
        tokio::task::spawn_blocking(move || {
            if let Some(helper) = std::env::var_os("SSH_ASKPASS").filter(|s| !s.is_empty()) {
                let output = std::process::Command::new(helper).arg(text)
                    .stdin(std::process::Stdio::null()).output()?;
                anyhow::ensure!(output.status.success(), "SSH prompt cancelled");
                let mut answer = Zeroizing::new(String::from_utf8(output.stdout)?);
                while answer.ends_with(['\r', '\n']) { answer.pop(); }
                Ok(answer)
            } else {
                rpassword::prompt_password(text).map(Zeroizing::new)
                    .context("no interactive SSH prompt available; configure SSH_ASKPASS or use an agent")
            }
        }).await?
    }
}

type Client = Handle<Verify>;

pub(super) async fn authenticate(
    client: &mut Client,
    target: &Target,
    prompt: &Prompt,
) -> Result<()> {
    let user = target.user.as_str();
    let opts = &target.options;
    let interactive = opts.batch_mode != Some(true);
    let mut result = client.authenticate_none(user).await?;
    if offered(&result, MethodKind::PublicKey)
        && opts.pubkey_authentication != Some(PubkeyAuthentication::No)
    {
        if opts.pubkey_authentication == Some(PubkeyAuthentication::HostBound) {
            bail!(AttachError::Unsupported);
        }
        let hash = client.best_supported_rsa_hash().await?.flatten();
        if opts.identity_agent.is_none() {
            #[cfg(unix)]
            let agent = AgentClient::connect_env().await;
            #[cfg(windows)]
            let agent = AgentClient::connect_named_pipe(
                std::env::var_os("SSH_AUTH_SOCK")
                    .unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into()),
            )
            .await;
            #[cfg(any(unix, windows))]
            if let Ok(mut agent) = agent {
                for identity in agent.request_identities().await? {
                    let key = identity.public_key();
                    if opts.identities_only == Some(true)
                        && !target.keys.iter().any(|path| {
                            let mut public = path.as_os_str().to_owned();
                            public.push(".pub");
                            keys::load_public_key(public)
                                .is_ok_and(|k| k.key_data() == key.key_data())
                        })
                    {
                        continue;
                    }
                    result = client
                        .authenticate_publickey_with(user, key.into_owned(), hash, &mut agent)
                        .await?;
                    if !offered(&result, MethodKind::PublicKey) {
                        break;
                    }
                }
            }
        }
        for path in &target.keys {
            if !offered(&result, MethodKind::PublicKey) {
                break;
            }
            if !path.try_exists()? {
                continue;
            }
            let key = match keys::load_secret_key(path, None) {
                Ok(key) => key,
                Err(keys::Error::KeyIsEncrypted) if interactive => {
                    let secret = prompt
                        .ask(format!("Passphrase for {}: ", path.display()))
                        .await?;
                    keys::load_secret_key(path, Some(&secret))?
                }
                Err(keys::Error::KeyIsEncrypted) => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("cannot read SSH key {}", path.display()));
                }
            };
            result = client
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(key.into(), hash))
                .await?;
        }
    }
    if interactive
        && opts.kbd_interactive_authentication != Some(false)
        && offered(&result, MethodKind::KeyboardInteractive)
    {
        let mut challenge = client
            .authenticate_keyboard_interactive_start(user, None)
            .await?;
        loop {
            match challenge {
                Challenge::Success => return Ok(()),
                Challenge::Failure {
                    remaining_methods,
                    partial_success,
                } => {
                    result = AuthResult::Failure {
                        remaining_methods,
                        partial_success,
                    };
                    break;
                }
                Challenge::InfoRequest {
                    instructions,
                    prompts,
                    ..
                } => {
                    let mut answers = Vec::new();
                    for field in prompts {
                        let answer = prompt
                            .ask(format!(
                                "{user}@{}: {instructions} {}",
                                target.host, field.prompt
                            ))
                            .await?;
                        answers.push(answer.to_string());
                    }
                    challenge = client
                        .authenticate_keyboard_interactive_respond(answers)
                        .await?;
                }
            }
        }
    }
    if interactive
        && opts.password_authentication != Some(false)
        && offered(&result, MethodKind::Password)
    {
        let secret = prompt
            .ask(format!("Password for {user}@{}: ", target.host))
            .await?;
        result = client.authenticate_password(user, secret.as_str()).await?;
    }
    anyhow::ensure!(result.success(), AttachError::Authentication);
    Ok(())
}

fn offered(result: &AuthResult, method: MethodKind) -> bool {
    matches!(result, AuthResult::Failure { remaining_methods, .. } if remaining_methods.contains(&method))
}
