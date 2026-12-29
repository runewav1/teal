//! Action-facing owner abstractions.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use super::{Mutation, Owner};
use crate::config::profiles::{self, Environment};
use crate::input::binding::Action;
use crate::user_actions::{self, ScriptContext, TextTarget};

#[derive(Clone)]
pub(crate) struct ActionContext {
    pub name: String,
    pub dir: String,
    pub link: Option<String>,
    pub origin: String,
    pub available: Vec<String>,
}

impl From<&ScriptContext> for ActionContext {
    fn from(script: &ScriptContext) -> Self {
        Self {
            name: script.name.clone(),
            dir: script.dir.clone(),
            link: script.link.clone(),
            origin: script.origin.clone(),
            available: script.available.clone(),
        }
    }
}

pub(crate) struct ActionCommand {
    pub id: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub available: bool,
    pub builtin: bool,
}

impl From<user_actions::Command> for ActionCommand {
    fn from(command: user_actions::Command) -> Self {
        Self {
            id: command.id,
            name: command.name,
            title: command.title,
            description: command.description,
            available: command.available,
            builtin: command.builtin,
        }
    }
}

pub(crate) struct ProfileInfo {
    pub id: String,
    pub name: String,
    pub command: String,
    pub environment: Option<&'static str>,
    pub distro: Option<String>,
}

pub(crate) enum ActionSubmission {
    PastePath(PathBuf),
    Paste(String),
    Copy(String),
    Binding { id: String, profile: Option<String> },
}

fn binding(id: &str, profile: Option<&str>) -> Result<Action> {
    let action = Action::parse(id)?;
    let Some(profile) = profile else {
        return Ok(action);
    };
    let selected = match action {
        Action::NewSplit(direction) => Action::NewSplitProfile(direction, profile.into()),
        Action::NewFloatingPane => Action::NewFloatingPaneProfile(profile.into()),
        _ => anyhow::bail!("bad_request: profile requires new_split or new_floating_pane"),
    };
    // Reject missing selections before queueing. The pane worker reads the
    // actual profile at launch, including after a picker exits.
    ensure!(profiles::exists(profile)?, "profile_not_found: {profile}");
    Ok(selected)
}

impl<'a> Owner<'a> {
    pub(crate) fn profiles(&self) -> Result<Vec<ProfileInfo>> {
        Ok(profiles::load()?
            .into_iter()
            .map(|profile| ProfileInfo {
                id: profile.id,
                name: profile.name,
                command: profile.command,
                environment: profile.environment.as_ref().map(Environment::name),
                distro: match profile.environment {
                    Some(Environment::Wsl { distro }) => distro,
                    _ => None,
                },
            })
            .collect())
    }

    pub(crate) fn action_context(&self, token: Option<u64>) -> Result<Option<ActionContext>> {
        Ok(self
            .caller(token)?
            .and_then(|terminal| terminal.action_script())
            .map(ActionContext::from))
    }

    pub(crate) fn available_actions(&self, token: Option<u64>) -> Result<Vec<String>> {
        if let Some(terminal) = self.caller(token)?
            && let Some(script) = terminal.action_script()
        {
            return Ok(script.available.clone());
        }
        Ok(self.available_ids().to_vec())
    }

    pub(crate) fn action_commands(&self, token: Option<u64>) -> Result<Vec<ActionCommand>> {
        let available = self.available_actions(token)?;
        Ok(user_actions::commands(Some(&available), self.renderer())
            .into_iter()
            .map(ActionCommand::from)
            .collect())
    }

    pub(crate) fn run_action(
        &self,
        token: Option<u64>,
        id: &str,
        profile: Option<&str>,
    ) -> Result<Mutation> {
        if let Some(token) = token {
            let focused = self.focused_terminal().context("Teal is not ready")?;
            ensure!(
                focused.token() == token,
                "the invoking pane is no longer focused"
            );
            ensure!(
                focused.action().is_none(),
                "use action.submit inside an action terminal"
            );
        }
        Ok(Mutation::Action(binding(id, profile)?))
    }

    pub(crate) fn submit_action(
        &self,
        token: Option<u64>,
        submission: ActionSubmission,
    ) -> Result<bool> {
        let token = token.context("action.submit requires a calling action terminal")?;
        ensure!(token != 0, "invalid pane token");
        let caller = self
            .caller(Some(token))?
            .context("not inside an action terminal")?;
        let action = caller.action().context("not inside an action terminal")?;
        let path = action
            .result_dir()
            .context("not inside an action script")?
            .join("result");
        let origin_id = format!("pane:{}", action.origin.get());
        let origin = self
            .terminals()
            .iter()
            .find(|terminal| terminal.id() == origin_id)
            .context("originating terminal closed")?;
        match submission {
            ActionSubmission::PastePath(file) => {
                ensure!(!origin.is_remote(), "local paths require a local origin");
                let text = origin.quote_paths(&[file])?;
                TextTarget::Paste.submit(&path, &text)?;
            }
            ActionSubmission::Paste(text) | ActionSubmission::Copy(text) if text.is_empty() => {
                return Ok(false);
            }
            ActionSubmission::Paste(text) => TextTarget::Paste.submit(&path, &text)?,
            ActionSubmission::Copy(text) => TextTarget::Copy.submit(&path, &text)?,
            ActionSubmission::Binding { id, profile } => {
                let action = binding(&id, profile.as_deref())?;
                let id = if profile.is_some() {
                    action.to_string()
                } else {
                    id
                };
                user_actions::submit_result(&path, &id)?;
            }
        }
        Ok(true)
    }
}
