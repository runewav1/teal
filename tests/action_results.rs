use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn copy_accepts_one_literal_or_piped_result() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("result");
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_teal"));
        cmd.arg("+action").env("TEAL_ACTION_RESULT", &path);
        cmd
    };
    for invalid in [
        ["--copy=x", "--paste=y"],
        ["--copy=x", "--stdin"],
        ["--copy=x", "--pid=1"],
    ] {
        assert!(!command().args(invalid).output()?.status.success());
        assert!(!path.exists());
    }
    assert!(command().arg("--copy=a=b").output()?.status.success());
    assert_eq!(std::fs::read_to_string(&path)?, "copy\na=b");
    std::fs::remove_file(&path)?;

    let mut child = command()
        .args(["--copy", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    let text = "  a\tb\r\n日本語\n";
    child.stdin.take().unwrap().write_all(text.as_bytes())?;
    assert!(child.wait()?.success());
    assert_eq!(std::fs::read_to_string(path)?, format!("copy\n{text}"));
    Ok(())
}
