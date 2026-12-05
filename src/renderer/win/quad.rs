//! Shared Direct3D 12 quad pipelines for pane composition, blur, and images.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1, D3D12_BLEND_DESC, D3D12_BLEND_INV_SRC_ALPHA, D3D12_BLEND_ONE,
    D3D12_BLEND_OP_ADD, D3D12_COLOR_WRITE_ENABLE_ALL, D3D12_COMPARISON_FUNC_ALWAYS,
    D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF, D3D12_CULL_MODE_NONE, D3D12_DEPTH_STENCIL_DESC,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_RANGE, D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
    D3D12_FILL_MODE_SOLID, D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
    D3D12_GRAPHICS_PIPELINE_STATE_DESC, D3D12_LOGIC_OP_NOOP, D3D12_PIPELINE_STATE_FLAG_NONE,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, D3D12_RASTERIZER_DESC, D3D12_RENDER_TARGET_BLEND_DESC,
    D3D12_ROOT_CONSTANTS, D3D12_ROOT_DESCRIPTOR_TABLE, D3D12_ROOT_PARAMETER,
    D3D12_ROOT_PARAMETER_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, D3D12_ROOT_SIGNATURE_DESC,
    D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12_SHADER_BYTECODE, D3D12_SHADER_VISIBILITY_ALL,
    D3D12_SHADER_VISIBILITY_PIXEL, D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
    D3D12_STATIC_SAMPLER_DESC, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, D3D12SerializeRootSignature,
    ID3D12Device, ID3D12PipelineState, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::s;

use super::text::{blob_message, compile_shader};
use crate::renderer::{SurfaceRect, effects::RoundedMask};

/// Root-constant count for pane composition.
pub(super) const CONSTANT_COUNT: u32 = 24;
pub(super) const IMAGE_CONSTANT_COUNT: u32 = 20;
pub(super) const FILTER_CONSTANT_COUNT: u32 = 36;

#[derive(Clone, Copy)]
pub(super) enum Shader {
    Composite,
    Layer,
    Blur,
    Image,
}

impl Shader {
    const fn constant_count(self) -> u32 {
        match self {
            Self::Blur => FILTER_CONSTANT_COUNT,
            Self::Image => IMAGE_CONSTANT_COUNT,
            _ => CONSTANT_COUNT,
        }
    }
}

pub(super) struct Pipeline {
    pub(super) root_signature: ID3D12RootSignature,
    pub(super) pipeline_state: ID3D12PipelineState,
}

pub(super) fn scissor(clip: SurfaceRect) -> RECT {
    RECT {
        left: clip.x as i32,
        top: clip.y as i32,
        right: (clip.x + clip.width) as i32,
        bottom: (clip.y + clip.height) as i32,
    }
}

/// Shared position and mask constants; each pixel shader owns the remaining values.
pub(super) fn mask_constants(
    mask: RoundedMask,
    position_scale: [f32; 2],
) -> [f32; CONSTANT_COUNT as usize] {
    let rect = mask.rect;
    let mut values = [0.0; CONSTANT_COUNT as usize];
    values[..4].copy_from_slice(&[
        rect.x as f32 + mask.offset[0],
        rect.y as f32 + mask.offset[1],
        rect.width as f32,
        rect.height as f32,
    ]);
    values[4..8].copy_from_slice(&mask.radii.map(|radius| radius.max(0.0)));
    values[8..10].copy_from_slice(&position_scale);
    values
}

pub(super) fn create_pipeline(device: &ID3D12Device, shader: Shader) -> Result<Pipeline> {
    let vertex_shader = compile_shader(include_str!("shaders/quad_vs.hlsl"), s!("vs_5_1"))?;
    let pixel_shader = compile_pixel_shader(shader)?;
    let root_signature = create_root_signature(device, shader)?;

    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: matches!(shader, Shader::Image | Shader::Layer).into(),
        LogicOpEnable: false.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        LogicOp: D3D12_LOGIC_OP_NOOP,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let rasterizer = D3D12_RASTERIZER_DESC {
        FillMode: D3D12_FILL_MODE_SOLID,
        CullMode: D3D12_CULL_MODE_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        MultisampleEnable: false.into(),
        AntialiasedLineEnable: false.into(),
        ForcedSampleCount: 0,
        ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF,
    };
    let depth = D3D12_DEPTH_STENCIL_DESC {
        DepthEnable: false.into(),
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
        DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        StencilEnable: false.into(),
        StencilReadMask: 0,
        StencilWriteMask: 0,
        FrontFace: Default::default(),
        BackFace: Default::default(),
    };
    let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
    rtv_formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;

    let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: ManuallyDrop::new(Some(root_signature.clone())),
        VS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: vertex_shader.as_ptr().cast(),
            BytecodeLength: vertex_shader.len(),
        },
        PS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: pixel_shader.as_ptr().cast(),
            BytecodeLength: pixel_shader.len(),
        },
        BlendState: blend,
        SampleMask: u32::MAX,
        RasterizerState: rasterizer,
        DepthStencilState: depth,
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        RTVFormats: rtv_formats,
        DSVFormat: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        NodeMask: 0,
        Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
        ..Default::default()
    };
    let mut desc = desc;
    let pipeline_state = unsafe { device.CreateGraphicsPipelineState(&desc) }
        .context("failed to create the quad pipeline state");
    unsafe { ManuallyDrop::drop(&mut desc.pRootSignature) };

    Ok(Pipeline {
        root_signature,
        pipeline_state: pipeline_state?,
    })
}

fn compile_pixel_shader(shader: Shader) -> Result<Vec<u8>> {
    const MASK: &str = include_str!("shaders/rounded_mask.hlsl");
    let shader = match shader {
        Shader::Composite | Shader::Layer => include_str!("shaders/composite_ps.hlsl"),
        Shader::Blur => include_str!("shaders/backdrop_blur_ps.hlsl"),
        Shader::Image => {
            return compile_shader(include_str!("shaders/image_ps.hlsl"), s!("ps_5_1"));
        }
    };
    compile_shader(&format!("{MASK}\n{shader}"), s!("ps_5_1"))
}

fn create_root_signature(device: &ID3D12Device, shader: Shader) -> Result<ID3D12RootSignature> {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: if matches!(shader, Shader::Composite | Shader::Layer) {
            3
        } else {
            1
        },
        ..Default::default()
    };
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
        MaxLOD: f32::MAX,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        ..Default::default()
    };
    let parameters = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: shader.constant_count(),
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
    ];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };

    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    unsafe {
        D3D12SerializeRootSignature(
            &desc,
            D3D_ROOT_SIGNATURE_VERSION_1,
            &mut blob,
            Some(&mut errors),
        )
    }
    .map_err(|error| {
        let message = errors
            .as_ref()
            .map(blob_message)
            .unwrap_or_else(|| error.message());
        anyhow::anyhow!("failed to serialize the quad root signature: {message}")
    })?;
    let blob = blob.context("root signature serialization returned no blob")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    unsafe { device.CreateRootSignature(0, bytes) }
        .context("failed to create the quad root signature")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shaders_compile() {
        compile_shader(include_str!("shaders/quad_vs.hlsl"), s!("vs_5_1"))
            .expect("quad vertex shader");
        compile_pixel_shader(Shader::Composite).expect("compositor pixel shader");
        compile_pixel_shader(Shader::Blur).expect("backdrop blur pixel shader");
        compile_pixel_shader(Shader::Image).expect("Kitty image pixel shader");
    }

    #[test]
    fn image_shaders_link_into_a_dx12_pipeline() {
        if let Some(device) = super::super::warp_device() {
            create_pipeline(&device, Shader::Image).expect("Kitty image pipeline");
            create_pipeline(&device, Shader::Layer).expect("premultiplied layer pipeline");
        }
    }
}
