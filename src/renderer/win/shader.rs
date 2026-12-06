//! Shared HLSL compiler for build-time bytecode and runtime shaders.

use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_DEBUG, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_SKIP_OPTIMIZATION, D3DCompile,
};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, ID3DInclude};
use windows::core::{PCSTR, s};

#[allow(dead_code, reason = "used by the build script and runtime fallback")]
pub(super) fn compile(source: &str, target: PCSTR, debug: bool) -> Result<Vec<u8>> {
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let mut flags = D3DCOMPILE_ENABLE_STRICTNESS;
    if debug {
        flags |= D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION;
    }

    let result = unsafe {
        D3DCompile(
            source.as_ptr() as *const c_void,
            source.len(),
            s!("teal_text.hlsl"),
            None,
            None::<&ID3DInclude>,
            s!("main"),
            target,
            flags,
            0,
            &mut blob,
            Some(&mut errors),
        )
    };

    if let Err(error) = result {
        let message = errors
            .as_ref()
            .map_or_else(|| error.message(), blob_message);
        bail!("shader compilation failed: {message}");
    }

    let blob = blob.context("shader compilation returned no bytecode")?;
    Ok(blob_bytes(&blob).to_vec())
}

pub(super) fn blob_message(blob: &ID3DBlob) -> String {
    String::from_utf8_lossy(blob_bytes(blob)).into_owned()
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // The buffer belongs to the blob and remains valid for this borrow.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}
