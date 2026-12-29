//! Action methods on the public API surface.

use std::path::PathBuf;

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::private;
use super::methods::Empty;
use super::{Queued, Resources};
use crate::api::Mutation;
use crate::input::pane::{Float, PaneAction, Split};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Executable binding ID from action.list.
    id: String,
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
        /// An executable ID from action.list.
        binding: String,
    },
    Pane(PaneAction),
}

impl From<Submission> for private::ActionSubmission {
    fn from(submission: Submission) -> Self {
        match submission {
            Submission::PastePath { paste_path } => {
                private::ActionSubmission::PastePath(paste_path)
            }
            Submission::Paste { paste } => private::ActionSubmission::Paste(paste),
            Submission::Copy { copy } => private::ActionSubmission::Copy(copy),
            Submission::Binding { binding } => {
                private::ActionSubmission::Binding(private::ActionRequest::Id(binding))
            }
            Submission::Pane(pane) => {
                private::ActionSubmission::Binding(private::ActionRequest::Pane(pane))
            }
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
        let mut run = |request| {
            *pending = Some(owner.run_action(token, request)?);
            Ok(Queued { queued: true })
        };
        self.method(
            PaneAction::SPLIT,
            "Split the focused pane",
            |args: Split| run(private::ActionRequest::Pane(PaneAction::Split(args))),
        )?;
        self.method(
            PaneAction::FLOAT,
            "Open a floating terminal",
            |args: Float| run(private::ActionRequest::Pane(PaneAction::Float(args))),
        )?;
        self.method(
            "action.run",
            "Dispatch a binding in the focused pane; scripts use action.submit to return a binding",
            |input: Run| run(private::ActionRequest::Id(input.id)),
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
