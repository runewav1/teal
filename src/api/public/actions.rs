//! Action methods on the public API surface.

use std::path::PathBuf;

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::private;
use super::methods::Empty;
use super::{Queued, Resources};
use crate::api::Mutation;

#[derive(Serialize, JsonSchema)]
struct Profile {
    /// Profile filename, used as the profile argument.
    id: String,
    name: String,
    command: String,
    environment: Option<&'static str>,
    distro: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Executable binding ID from action.list, e.g. new_split:right.
    id: String,
    /// Profile ID from profile.list for new_split or new_floating_pane.
    profile: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum Submission {
    /// Quote a single local path according to the origin's shell.
    PastePath {
        paste_path: PathBuf,
    },
    Paste {
        paste: String,
    },
    Copy {
        copy: String,
    },
    Binding {
        /// A Teal binding ID such as new_split:right.
        binding: String,
        /// Profile ID from profile.list for new_split or new_floating_pane.
        profile: Option<String>,
    },
}

impl From<Submission> for private::ActionSubmission {
    fn from(submission: Submission) -> Self {
        match submission {
            Submission::PastePath { paste_path } => {
                private::ActionSubmission::PastePath(paste_path)
            }
            Submission::Paste { paste } => private::ActionSubmission::Paste(paste),
            Submission::Copy { copy } => private::ActionSubmission::Copy(copy),
            Submission::Binding { binding, profile } => private::ActionSubmission::Binding {
                id: binding,
                profile,
            },
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Action {
    pub id: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub available: bool,
    pub builtin: bool,
}

impl From<private::ActionCommand> for Action {
    fn from(command: private::ActionCommand) -> Self {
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

#[derive(Serialize, JsonSchema)]
pub(super) struct ActionContext {
    pub name: String,
    pub dir: String,
    /// Hovered link at invocation, before the popup took focus.
    pub link: Option<String>,
    pub origin: String,
    pub available: Vec<String>,
}

impl From<private::ActionContext> for ActionContext {
    fn from(context: private::ActionContext) -> Self {
        Self {
            name: context.name,
            dir: context.dir,
            link: context.link,
            origin: context.origin,
            available: context.available,
        }
    }
}

impl Resources<'_> {
    pub(super) fn profile_methods(&mut self) -> Result<()> {
        self.method(
            "profile.list",
            "List terminal profiles by ID for splits and floating panes",
            |_: Empty| {
                Ok(private::profiles()?
                    .into_iter()
                    .map(|p| Profile {
                        id: p.id,
                        name: p.name,
                        command: p.command,
                        environment: p.environment,
                        distro: p.distro,
                    })
                    .collect::<Vec<_>>())
            },
        )
    }

    pub(super) fn action_methods(
        &mut self,
        owner: &private::Owner<'_>,
        token: Option<u64>,
        pending: &mut Option<Mutation>,
    ) -> Result<()> {
        self.method(
            "action.list",
            "Named commands and installed scripts with binding IDs",
            |_: Empty| {
                Ok(owner
                    .action_commands(token)?
                    .into_iter()
                    .map(Action::from)
                    .collect::<Vec<_>>())
            },
        )?;
        self.method(
            "action.run",
            "Dispatch a binding in the focused pane; scripts use action.submit to return a binding",
            |run: Run| {
                *pending = Some(owner.run_action(token, &run.id, run.profile.as_deref())?);
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "action.submit",
            "Return one result to the calling script's origin on successful exit",
            |input: Submission| {
                Ok(Queued {
                    queued: owner.submit_action(token, input.into())?,
                })
            },
        )
    }
}
