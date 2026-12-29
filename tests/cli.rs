use std::process::Command;

const TEAL: &str = env!("CARGO_BIN_EXE_teal");

#[test]
fn redirected_cli_text_is_complete_and_line_terminated() {
    for args in [
        &["+help"][..],
        &["+version"],
        &["+ssh", "--help"],
        &["+ssh", "--devices", "--help"],
        &["+device", "--help"],
        &["+show-config", "--default"],
    ] {
        let output = Command::new(TEAL)
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.ends_with(b"\n"), "{args:?}");
        assert!(!output.stdout.contains(&b'\r'), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn remote_help_keeps_device_commands_under_ssh() {
    let help = |args: &[&str]| {
        let output = Command::new(TEAL)
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(!output.stdout.contains(&0x1b));
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(!help(&["-h"]).contains("+device"));
    let ssh = help(&["+ssh", "-h"]);
    assert_eq!(ssh, help(&["+ssh"]));
    assert!(ssh.contains("--devices --help"));
    let devices = help(&["+ssh", "--devices", "-h"]);
    assert_eq!(devices, help(&["+device", "--help"]));
    assert!(devices.contains("revoke <id>"));
    assert!(!ssh.contains("revoke"));
    let create = help(&["+ssh", "--devices", "create", "-h"]);
    assert!(create.contains("--init-parent"));
    assert!(!devices.contains("--init-parent"));
}

#[test]
fn errors_finish_on_stderr_and_set_the_exit_code() {
    for args in [
        &["+missing"][..],
        &["+show-config", "--missing"],
        &["+ssh", "home", "--auth=invalid"],
        &["+ssh", "--devices", "revoke"],
    ] {
        let output = Command::new(TEAL).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(output.stderr.starts_with(b"teal: "));
        assert!(output.stderr.ends_with(b"\n"));
    }
}

#[cfg(windows)]
#[test]
fn windows_shells_can_wait_for_teal() {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(TEAL).unwrap();
    let mut offset = [0; 4];
    file.seek(SeekFrom::Start(0x3c)).unwrap();
    file.read_exact(&mut offset).unwrap();
    // PE signature + COFF header + Subsystem offset in the optional header.
    file.seek(SeekFrom::Start(
        u64::from(u32::from_le_bytes(offset)) + 24 + 68,
    ))
    .unwrap();
    let mut subsystem = [0; 2];
    file.read_exact(&mut subsystem).unwrap();
    assert_eq!(u16::from_le_bytes(subsystem), 3, "expected Windows CUI");
}
