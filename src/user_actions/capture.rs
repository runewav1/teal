//! On-demand plain text from the pane that launched a script. Keep large
//! buffers off the control socket and out of the process environment.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use crate::control;
use crate::terminal::point::Tag;
use crate::workspace::Workspace;

pub(crate) enum Capture {
    Selection,
    Region(Tag),
}

impl Capture {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "selection" => Self::Selection,
            "screen" => Self::Region(Tag::Viewport),
            "scrollback" => Self::Region(Tag::History),
            "buffer" => Self::Region(Tag::Screen),
            _ => bail!("expected --read=selection, screen, scrollback or buffer"),
        })
    }
}

pub(crate) fn read_capture(name: &str) -> Result<()> {
    Capture::parse(name)?;
    let result = std::env::var_os(super::RESULT_ENV)
        .context("--read is only available inside an action script")?;
    let dir = Path::new(&result)
        .parent()
        .context("missing action directory")?;
    let token: u64 = std::env::var(crate::session::PANE_TOKEN_ENV)?.parse()?;
    let file = control::request(None, &format!("capture\n{token}\n{name}"))?;
    ensure!(
        file.strip_prefix("capture-").is_some_and(
            |suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        ),
        "invalid capture name"
    );
    let path = tempfile::TempPath::try_from_path(dir.join(file))?;
    let mut input = std::fs::File::open(&path)?;
    match io::copy(&mut input, &mut io::stdout().lock()) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map(|_| ()).map_err(Into::into),
    }
}

pub(crate) fn start_capture(
    workspace: &mut Workspace,
    request: &str,
    trim: bool,
    reply: std::sync::mpsc::Sender<Result<String>>,
) -> Result<()> {
    let (token, name) = request.split_once('\n').context("missing capture source")?;
    let token: u64 = token.parse()?;
    let source = Capture::parse(name)?;
    let action = workspace
        .sessions_mut()
        .find(|(_, session)| session.token == token)
        .and_then(|(_, session)| session.action.as_ref())
        .context("action terminal is no longer available")?;
    let dir = action
        .result
        .as_ref()
        .context("missing action directory")?
        .path()
        .to_owned();
    let origin = action.origin;
    let capture = workspace
        .session(origin)
        .context("originating pane closed")?
        .capture_text(source, trim);
    std::thread::Builder::new()
        .name("teal-action-read".into())
        .spawn(move || {
            let result = (|| -> Result<String> {
                let mut file = tempfile::Builder::new()
                    .prefix("capture-")
                    .tempfile_in(dir)?;
                file.write_all(capture().as_bytes())?;
                let (_, path) = file.keep()?;
                Ok(path.file_name().unwrap().to_string_lossy().into_owned())
            })();
            let _ = reply.send(result);
        })?;
    Ok(())
}
