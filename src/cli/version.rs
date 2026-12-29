//! `+version` / `--version`.

use anyhow::Result;
use serde::Serialize;

use super::{
    output::{Format, row},
    style::Style,
};

#[derive(Serialize)]
struct Build {
    version: &'static str,
    channel: &'static str,
    arch: &'static str,
    os: &'static str,
    mode: &'static str,
    renderer: &'static str,
    font_engine: &'static str,
    runtime: &'static str,
    device_auth: &'static str,
}

/// Print version and build information.
pub fn run(args: &[&str]) -> Result<u8> {
    let format = if args.contains(&"--json") {
        Format::Json
    } else {
        Format::Text
    };
    let build = Build {
        version: env!("CARGO_PKG_VERSION"),
        channel: option_env!("TEAL_CHANNEL").unwrap_or("local"),
        arch: std::env::consts::ARCH,
        os: std::env::consts::OS,
        mode: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        renderer: renderer(),
        font_engine: "fontdb + rustybuzz",
        runtime: "winit",
        device_auth: "TPM",
    };
    format.print(&build, text)?;
    Ok(0)
}

fn text(build: &Build) -> String {
    let style = Style::stdout();
    let channel = style.dim(&format!("({})", build.channel));
    let mut out = format!("Teal {} {channel}\n\n", build.version);
    let target = format!("{} / {} / {}", build.arch, build.os, build.mode);
    for (label, value) in [
        ("Target", target.as_str()),
        ("Renderer", build.renderer),
        ("Font engine", build.font_engine),
        ("Runtime", build.runtime),
        ("Device auth", build.device_auth),
    ] {
        row(&mut out, style, label, value);
    }
    out
}

const fn renderer() -> &'static str {
    if cfg!(windows) {
        "Direct3D 12"
    } else if cfg!(target_os = "linux") {
        "Vulkan"
    } else {
        "unsupported (headless)"
    }
}
