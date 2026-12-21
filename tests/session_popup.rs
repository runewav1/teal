use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;
use teal::pty::{Pty, PtySize, session_editor_command};

#[test]
fn edit_from_an_action_returns_the_requested_host_without_opening_an_editor() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let result = dir.path().join("result");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_teal"))
        .args(["+ssh", "user@other", "--edit"])
        .env("TEAL_PANE_TOKEN", "12")
        .env("TEAL_ACTION_RESULT", &result)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(result)?, "edit_sessions:user@other");
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn session_popup_waits_for_acknowledgement_on_error() -> anyhow::Result<()> {
    let mut cmd = session_editor_command(std::path::Path::new(env!("CARGO_BIN_EXE_teal")));
    cmd.env("TEAL_EDIT_HOST", "-invalid");
    let mut pty = Pty::spawn(
        cmd,
        PtySize {
            rows: 24,
            cols: 100,
            ..Default::default()
        },
    )?;
    let mut reader = pty.reader()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n) = reader.read(&mut bytes) {
            if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut output = Vec::new();
    while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(5)) {
        // ConPTY asks the terminal for its initial cursor position.
        if chunk.windows(4).any(|bytes| bytes == b"\x1b[6n") {
            pty.write_all(b"\x1b[1;1R")?;
        }
        output.extend(chunk);
        if String::from_utf8_lossy(&output).contains("Press Enter") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("Press Enter") && text.contains("Could not edit sessions"),
        "exit: {:?}, output: {text:?}",
        pty.try_wait()?
    );
    assert!(pty.try_wait()?.is_none());
    pty.write_all(b"\r")?;
    Ok(())
}
