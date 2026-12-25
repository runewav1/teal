//! SSH prompts are local UI. Neither the shell nor the attachment stream
//! should ever see keyboard events intended for a credential prompt.

use anyhow::{Context, Result};
use tokio::sync::oneshot;
use winit::event_loop::EventLoopProxy;
use zeroize::Zeroizing;

use crate::session::SessionEvent;

#[derive(Clone)]
pub(crate) enum Prompt {
    Terminal,
    Pane(u64, EventLoopProxy<SessionEvent>),
    Background,
}

#[derive(Debug)]
pub(crate) struct InteractionRequired;

impl std::fmt::Display for InteractionRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SSH requires an interactive login")
    }
}

impl std::error::Error for InteractionRequired {}

#[derive(Debug)]
pub struct Request {
    pub(crate) message: String,
    reply: oneshot::Sender<Zeroizing<String>>,
}

impl Prompt {
    pub async fn ask(&self, message: String) -> Result<Zeroizing<String>> {
        let text = prompt_text(&message);
        match self {
            Self::Background => Err(InteractionRequired.into()),
            Self::Pane(token, proxy) => {
                let (reply, answer) = oneshot::channel();
                let request = Request {
                    message: text,
                    reply,
                };
                proxy
                    .send_event(SessionEvent::SshPrompt {
                        token: *token,
                        request,
                    })
                    .map_err(|_| anyhow::anyhow!("SSH pane closed"))?;
                answer.await.context("SSH prompt cancelled")
            }
            Self::Terminal => tokio::task::spawn_blocking(move || terminal(text)).await?,
        }
    }
}

// Keyboard-interactive challenges may contain untrusted server text.
fn prompt_text(message: &str) -> String {
    message
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(1024)
        .collect()
}

fn terminal(text: String) -> Result<Zeroizing<String>> {
    if let Some(helper) = std::env::var_os("SSH_ASKPASS").filter(|s| !s.is_empty()) {
        let output = std::process::Command::new(helper)
            .arg(text)
            .stdin(std::process::Stdio::null())
            .output()?;
        anyhow::ensure!(output.status.success(), "SSH prompt cancelled");
        let mut answer = Zeroizing::new(String::from_utf8(output.stdout)?);
        while answer.ends_with(['\r', '\n']) {
            answer.pop();
        }
        Ok(answer)
    } else {
        rpassword::prompt_password(text)
            .map(Zeroizing::new)
            .context("no interactive SSH prompt available; configure SSH_ASKPASS or use an agent")
    }
}

// Intentionally no Debug or Clone: the answer may contain a secret.
pub(crate) struct Pending {
    reply: Option<oneshot::Sender<Zeroizing<String>>>,
    answer: Zeroizing<String>,
}

impl Pending {
    pub fn new(request: Request) -> Self {
        Self {
            reply: Some(request.reply),
            answer: Zeroizing::new(String::with_capacity(4096)),
        }
    }

    pub fn push(&mut self, text: &str) {
        if text.len() <= 4096 - self.answer.len() && !text.chars().any(char::is_control) {
            self.answer.push_str(text);
        }
    }

    fn submit(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(std::mem::take(&mut self.answer));
        }
    }

    /// Returns true when input has been submitted or cancelled.
    pub fn key(
        &mut self,
        event: &winit::event::KeyEvent,
        mods: winit::keyboard::ModifiersState,
    ) -> bool {
        use crate::input::winit_bridge;
        use winit::keyboard::{Key, NamedKey};
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => return true,
            Key::Character(c) if mods.control_key() && c.eq_ignore_ascii_case("c") => return true,
            Key::Named(NamedKey::Enter) => {
                self.submit();
                return true;
            }
            Key::Named(NamedKey::Backspace) => {
                self.answer.pop();
            }
            _ if winit_bridge::paste_shortcut_key(event, mods).is_some() => {
                if let Ok(text) = crate::input::clipboard::read_text() {
                    self.push(&Zeroizing::new(text));
                }
            }
            _ => {
                if let Some(text) = &event.text {
                    self.push(text);
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_cannot_write_terminal_controls() {
        let text = prompt_text("\x1b]52;c;payload\x07\r\n\u{202e}OTP: ");
        assert_eq!(text, "]52;c;payloadOTP: ");
        assert_eq!(prompt_text(&"a".repeat(4000)).len(), 1024);
    }

    #[test]
    fn hidden_input_rejects_multiline_paste_and_cancels_on_drop() {
        let (reply, mut answer) = oneshot::channel();
        let mut prompt = Pending::new(Request {
            message: String::new(),
            reply,
        });
        prompt.push("pä");
        prompt.push("bad\npaste");
        prompt.push("ss");
        prompt.submit();
        assert_eq!(answer.try_recv().unwrap().as_str(), "päss");

        let (reply, mut answer) = oneshot::channel();
        let prompt = Pending::new(Request {
            message: String::new(),
            reply,
        });
        drop(prompt);
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }
}
