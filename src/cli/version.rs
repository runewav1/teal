//! `+version` / `--version`.
//!
//! Ports the shape of `src/cli/version.zig` for the information Teal actually
//! has at compile time.
//!
//! # Divergence from Ghostty
//!
//! - Teal has no build configuration object, commit hash, libxev backend, or
//!   GTK/libadwaita versions. Those sections are replaced with the Cargo
//!   package version, the Rust target, and the enabled backend names.
//! - No terminal hyperlink is emitted for a commit hash.

use anyhow::Result;

/// Print version and build information.
pub fn run() -> Result<u8> {
    let version = env!("CARGO_PKG_VERSION");

    println!("Teal {version}");
    println!();
    println!("Version");
    println!("  - version: {version}");
    println!("  - channel: {}", channel());

    println!("Build Config");
    println!("  - target      : {}", std::env::consts::ARCH);
    println!("  - os          : {}", std::env::consts::OS);
    println!("  - build mode  : {}", build_mode());
    println!("  - font engine : fontdb + rustybuzz");
    println!("  - renderer    : {}", renderer());
    println!("  - app runtime : winit");
    println!(
        "  - device auth : {}",
        if cfg!(feature = "tpm") {
            "TPM"
        } else {
            "disabled"
        }
    );

    Ok(0)
}

fn channel() -> &'static str {
    option_env!("TEAL_CHANNEL").unwrap_or("local")
}

const fn build_mode() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

const fn renderer() -> &'static str {
    if cfg!(windows) {
        "direct3d 12"
    } else {
        "unsupported (headless)"
    }
}
