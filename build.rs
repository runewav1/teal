#[cfg(windows)]
#[path = "src/renderer/win/shader.rs"]
mod shader;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(teal_embedded_shaders)");
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS")? == "windows" && std::env::var("PROFILE")? == "release"
    {
        build_windows_shaders()?;
    }
    Ok(())
}

#[cfg(windows)]
fn build_windows_shaders() -> anyhow::Result<()> {
    use std::{fs, path::PathBuf};

    use anyhow::Context;
    use windows::core::s;

    println!("cargo:rerun-if-changed=src/renderer/win/shader.rs");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").context("OUT_DIR is missing")?);
    let mask_path = "src/renderer/win/shaders/rounded_mask.hlsl";
    println!("cargo:rerun-if-changed={mask_path}");
    let mask =
        fs::read_to_string(mask_path).with_context(|| format!("failed to read {mask_path}"))?;
    for (name, target, rounded_mask) in [
        ("text_vs", s!("vs_5_1"), false),
        ("text_ps", s!("ps_5_1"), false),
        ("quad_vs", s!("vs_5_1"), false),
        ("composite_ps", s!("ps_5_1"), true),
        ("backdrop_blur_ps", s!("ps_5_1"), true),
        ("image_ps", s!("ps_5_1"), false),
        ("trail_vs", s!("vs_5_1"), false),
        ("trail_ps", s!("ps_5_1"), false),
    ] {
        let source_path = format!("src/renderer/win/shaders/{name}.hlsl");
        println!("cargo:rerun-if-changed={source_path}");
        let source = fs::read_to_string(&source_path)
            .with_context(|| format!("failed to read {source_path}"))?;
        let source = if rounded_mask {
            format!("{mask}\n{source}")
        } else {
            source
        };
        let bytecode = shader::compile(&source, target, false)
            .with_context(|| format!("failed to compile {source_path}"))?;
        let output = out_dir.join(format!("{name}.dxbc"));
        fs::write(&output, bytecode)
            .with_context(|| format!("failed to write {}", output.display()))?;
    }
    println!("cargo:rustc-cfg=teal_embedded_shaders");
    Ok(())
}
