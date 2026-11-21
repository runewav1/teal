//! Direct3D 12 cursor trail pipeline.
//!
//! Draws one [`TrailQuad`] from [`crate::renderer::cursor_trail`] as two
//! triangles generated from `SV_VertexID`; the corners arrive as root
//! constants, so there are no buffers. The output is premultiplied and blended
//! with `ONE`/`INV_SRC_ALPHA`, Kitty's and Partty's blend, which is also the
//! format of the acrylic composition swap chain.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1, D3D12_BLEND_DESC, D3D12_BLEND_INV_SRC_ALPHA, D3D12_BLEND_ONE,
    D3D12_BLEND_OP_ADD, D3D12_COLOR_WRITE_ENABLE_ALL, D3D12_COMPARISON_FUNC_ALWAYS,
    D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF, D3D12_CULL_MODE_NONE, D3D12_DEPTH_STENCIL_DESC,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_FILL_MODE_SOLID, D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    D3D12_LOGIC_OP_NOOP, D3D12_PIPELINE_STATE_FLAG_NONE, D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
    D3D12_RASTERIZER_DESC, D3D12_RENDER_TARGET_BLEND_DESC, D3D12_ROOT_CONSTANTS,
    D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_SIGNATURE_DESC, D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12_SHADER_BYTECODE,
    D3D12_SHADER_VISIBILITY_ALL, D3D12_VIEWPORT, D3D12SerializeRootSignature, ID3D12Device,
    ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::s;

use super::text::{blob_message, compile_shader};
use crate::renderer::cursor_trail::TrailQuad;

/// `Trail` cbuffer size in 32-bit values; see `trail_vs.hlsl`.
const CONSTANT_COUNT: u32 = 20;

struct Pipeline {
    root_signature: ID3D12RootSignature,
    pipeline_state: ID3D12PipelineState,
}

/// GPU state for the cursor trail. The root signature and PSO are created on
/// the first frame that draws a trail.
pub(super) struct TrailPipeline {
    device: ID3D12Device,
    pipeline: Option<Pipeline>,
    position_scale: [f32; 2],
    viewport: D3D12_VIEWPORT,
    scissor: RECT,
}

impl TrailPipeline {
    pub(super) fn new(device: &ID3D12Device) -> Self {
        let mut pipeline = Self {
            device: device.clone(),
            pipeline: None,
            position_scale: [1.0, -1.0],
            viewport: D3D12_VIEWPORT::default(),
            scissor: RECT::default(),
        };
        pipeline.set_viewport(1, 1);
        pipeline
    }

    pub(super) fn set_viewport(&mut self, width: u32, height: u32) {
        let width = width.max(1) as f32;
        let height = height.max(1) as f32;
        self.position_scale = [2.0 / width, -2.0 / height];
        self.viewport = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width,
            Height: height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        self.scissor = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
    }

    /// Record the trail. The render target must already be bound.
    pub(super) fn draw(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        quad: &TrailQuad,
        scissor: Option<RECT>,
    ) -> Result<()> {
        if self.pipeline.is_none() {
            self.pipeline = Some(create_pipeline(&self.device)?);
        }
        let Some(pipeline) = &self.pipeline else {
            return Ok(());
        };

        let opacity = quad.opacity.clamp(0.0, 1.0);
        let [c0, c1, c2, c3] = quad.corners;
        let values: [f32; CONSTANT_COUNT as usize] = [
            c0[0],
            c0[1],
            c1[0],
            c1[1],
            c2[0],
            c2[1],
            c3[0],
            c3[1],
            quad.cursor_rect[0],
            quad.cursor_rect[1],
            quad.cursor_rect[2],
            quad.cursor_rect[3],
            quad.color[0] * opacity,
            quad.color[1] * opacity,
            quad.color[2] * opacity,
            opacity,
            self.position_scale[0],
            self.position_scale[1],
            0.0,
            0.0,
        ];

        unsafe {
            command_list.SetGraphicsRootSignature(&pipeline.root_signature);
            command_list.SetPipelineState(&pipeline.pipeline_state);
            command_list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            command_list.RSSetViewports(&[self.viewport]);
            command_list.RSSetScissorRects(&[scissor.unwrap_or(self.scissor)]);
            command_list.SetGraphicsRoot32BitConstants(
                0,
                CONSTANT_COUNT,
                values.as_ptr() as *const c_void,
                0,
            );
            command_list.DrawInstanced(6, 1, 0, 0);
        }
        Ok(())
    }
}

fn create_pipeline(device: &ID3D12Device) -> Result<Pipeline> {
    let vertex_shader = compile_shader(include_str!("../shaders/trail_vs.hlsl"), s!("vs_5_1"))?;
    let pixel_shader = compile_shader(include_str!("../shaders/trail_ps.hlsl"), s!("ps_5_1"))?;
    let root_signature = create_root_signature(device)?;

    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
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
        // A concave trail produces triangles of either winding.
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
            pShaderBytecode: vertex_shader.as_ptr() as *const c_void,
            BytecodeLength: vertex_shader.len(),
        },
        PS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: pixel_shader.as_ptr() as *const c_void,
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
        .context("failed to create the cursor trail pipeline state");
    unsafe { ManuallyDrop::drop(&mut desc.pRootSignature) };

    Ok(Pipeline {
        root_signature,
        pipeline_state: pipeline_state?,
    })
}

fn create_root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let parameters = [D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: CONSTANT_COUNT,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }];
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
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
        anyhow::anyhow!("failed to serialize the cursor trail root signature: {message}")
    })?;
    let blob = blob.context("root signature serialization returned no blob")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    unsafe { device.CreateRootSignature(0, bytes) }
        .context("failed to create the cursor trail root signature")
}
