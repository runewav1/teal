use std::process::Command;

#[test]
fn inherited_result_path_cannot_redirect_actions() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("result");
    let output = Command::new(env!("CARGO_BIN_EXE_teal"))
        .args(["+action", "--copy=x"])
        .env_remove("TEAL_PANE_TOKEN")
        .env("TEAL_ACTION_RESULT", &path)
        .output()?;
    assert!(!output.status.success());
    assert!(!path.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn results_resolve_the_calling_script_through_its_owner() -> anyhow::Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;

    let dir = tempfile::tempdir()?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    let path = dir.path().join("result");
    let listener = UnixListener::bind(dir.path().join("action-v1-42.sock"))?;
    let reply = format!("ok\n{}", dir.path().display());
    let owner = std::thread::spawn(move || -> std::io::Result<()> {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept()?;
            let mut header = [0; 4];
            stream.read_exact(&mut header)?;
            let mut request = vec![0; u32::from_le_bytes(header) as usize];
            stream.read_exact(&mut request)?;
            assert_eq!(request, b"action-dir\n12");
            stream.write_all(&(reply.len() as u32).to_le_bytes())?;
            stream.write_all(reply.as_bytes())?;
        }
        Ok(())
    });
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_teal"));
        cmd.env("TEAL_RUNTIME_DIR", dir.path())
            .env("TEAL_PID", "42")
            .env("TEAL_PANE_TOKEN", "12");
        cmd
    };
    for invalid in [
        ["--copy=x", "--paste=y"],
        ["--copy=x", "--stdin"],
        ["--copy=x", "--pid=1"],
    ] {
        assert!(
            !command()
                .arg("+action")
                .args(invalid)
                .output()?
                .status
                .success()
        );
        assert!(!path.exists());
    }
    let output = command().args(["+action", "--copy=a=b"]).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&path)?, "copy\na=b");
    std::fs::remove_file(&path)?;

    let mut child = command()
        .args(["+action", "--copy", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    let text = "  a\tb\r\n日本語\n";
    child.stdin.take().unwrap().write_all(text.as_bytes())?;
    assert!(child.wait()?.success());
    assert_eq!(std::fs::read_to_string(&path)?, format!("copy\n{text}"));
    std::fs::remove_file(&path)?;
    let output = command().args(["+ssh", "user@other", "--edit"]).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(path)?, "edit_sessions:user@other");
    assert!(output.stdout.is_empty());
    owner.join().unwrap()?;
    Ok(())
}
