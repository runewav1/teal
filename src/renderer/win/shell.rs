//! Direct3D 12 application-shell pipeline.
//!
//! Draws the platform-neutral shell panels as rounded rectangles. Each
//! panel is one `DrawInstanced(6, 1)` whose geometry, corner radii, and colors
//! arrive as root constants, so the shell has no vertex or instance resources.
//! Panels are few (chrome plus the command island), so one draw per panel is
//! cheaper than maintaining an instance buffer.
//!
//! The output is premultiplied and blended with `ONE`/`INV_SRC_ALPHA`, matching
//! the acrylic composition swap chain and the cursor trail.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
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
    D3D12_STATIC_SAMPLER_DESC, D3D12_TEXTURE_ADDRESS_MODE_CLAMP, D3D12_VIEWPORT,
    D3D12SerializeRootSignature, ID3D12Device, ID3D12GraphicsCommandList, ID3D12PipelineState,
    ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};
use windows::core::s;

use super::text::{blob_message, compile_shader};
use crate::config::ui::UiConfig;
use crate::font::FontStack;
use crate::renderer::shell::{ShellLineLayout, ShellPanel, ShellText};
use crate::renderer::{SurfaceRect, effects::RoundedMask};

pub(super) struct ShellFont {
    pub(super) stack: FontStack,
    system_size: f32,
    layout: Option<MeasuredLine>,
}

struct MeasuredLine {
    text: Box<str>,
    size_px: f32,
    bold: bool,
    layout: Arc<ShellLineLayout>,
}

impl ShellFont {
    pub(super) fn select<'a>(
        font: &'a mut Option<Self>,
        config: &UiConfig,
        dpi: f32,
        size: Option<f32>,
    ) -> Result<&'a mut Self> {
        let font = match font {
            Some(font) => font,
            slot => {
                let (system_family, system_size) = system_ui_font();
                let size = size.or(config.font_size).unwrap_or(system_size);
                let stack = FontStack::load_ui(
                    config.font_family.as_deref(),
                    &system_family,
                    crate::renderer::raster_font_px(size, dpi),
                )?;
                slot.insert(Self {
                    stack,
                    system_size,
                    layout: None,
                })
            }
        };
        let size = size.or(config.font_size).unwrap_or(font.system_size);
        font.stack
            .set_size(crate::renderer::raster_font_px(size, dpi))?;
        Ok(font)
    }

    pub(super) fn measure(&mut self, label: &ShellText<'_>) -> Arc<ShellLineLayout> {
        let size_px = self.stack.size_px();
        if let Some(line) = &self.layout
            && line.size_px == size_px
            && line.bold == label.bold
            && *line.text == *label.text
        {
            return Arc::clone(&line.layout);
        }
        let layout = Arc::new(ShellLineLayout::new(
            &mut self.stack,
            label.text,
            label.bold,
        ));
        self.layout = Some(MeasuredLine {
            text: label.text.into(),
            size_px,
            bold: label.bold,
            layout: Arc::clone(&layout),
        });
        layout
    }
}

fn system_ui_font() -> (String, f32) {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // Request the message font at 96 DPI, in the same units as ui:font-size.
    if unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(std::ptr::from_mut(&mut metrics).cast()),
            0,
            96,
        )
    }
    .is_ok()
    {
        let font = metrics.lfMessageFont;
        let name = String::from_utf16_lossy(
            font.lfFaceName
                .split(|&ch| ch == 0)
                .next()
                .unwrap_or_default(),
        );
        if !name.is_empty() {
            let size = if font.lfHeight == 0 {
                12.0
            } else {
                font.lfHeight.unsigned_abs() as f32
            };
            return (name, size);
        }
    }
    ("Segoe UI".into(), 12.0)
}

/// Root-constant count; see `shell_vs.hlsl`.
pub(super) const CONSTANT_COUNT: u32 = 24;
pub(super) const IMAGE_CONSTANT_COUNT: u32 = 20;
pub(super) const FILTER_CONSTANT_COUNT: u32 = 36;

#[derive(Clone, Copy)]
pub(super) enum Shader {
    Panel,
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

/// GPU state for the shell layer. The shaders, root signature, and PSO are
/// created on the first non-empty frame, so a host that never opens a shell
/// surface pays nothing.
pub(super) struct ShellPipeline {
    device: ID3D12Device,
    pipeline: Option<Pipeline>,
    position_scale: [f32; 2],
    viewport: D3D12_VIEWPORT,
    surface: SurfaceRect,
}

impl ShellPipeline {
    pub(super) fn new(device: &ID3D12Device) -> Self {
        let mut pipeline = Self {
            device: device.clone(),
            pipeline: None,
            position_scale: [1.0, -1.0],
            viewport: D3D12_VIEWPORT::default(),
            surface: SurfaceRect::default(),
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
        self.surface = SurfaceRect {
            x: 0,
            y: 0,
            width: width as u32,
            height: height as u32,
        };
    }

    /// Record a panel. The render target must already be bound.
    pub(super) fn draw(
        &mut self,
        command_list: &ID3D12GraphicsCommandList,
        panel: &ShellPanel,
    ) -> Result<()> {
        let clip = panel.mask().visible_in(self.surface);
        if clip.is_empty()
            || (panel.fill[3] == 0 && (panel.border[3] == 0 || panel.border_width <= 0.0))
        {
            return Ok(());
        }
        if self.pipeline.is_none() {
            self.pipeline = Some(create_pipeline(&self.device, Shader::Panel)?);
        }
        let Some(pipeline) = &self.pipeline else {
            return Ok(());
        };

        unsafe {
            command_list.SetGraphicsRootSignature(&pipeline.root_signature);
            command_list.SetPipelineState(&pipeline.pipeline_state);
            command_list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            command_list.RSSetViewports(&[self.viewport]);
            command_list.RSSetScissorRects(&[scissor(clip)]);
        }

        let values = constants(panel, self.position_scale);
        unsafe {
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
    values[20..22].copy_from_slice(&mask.shoulders);
    values
}

fn constants(panel: &ShellPanel, position_scale: [f32; 2]) -> [f32; CONSTANT_COUNT as usize] {
    let mut values = mask_constants(panel.mask(), position_scale);
    values[10] = panel.border_width.max(0.0);
    values[12..16].copy_from_slice(&panel.fill.map(|channel| f32::from(channel) / 255.0));
    values[16..20].copy_from_slice(&panel.border.map(|channel| f32::from(channel) / 255.0));
    values
}

pub(super) fn create_pipeline(device: &ID3D12Device, shader: Shader) -> Result<Pipeline> {
    let source = include_str!("shaders/shell_vs.hlsl");
    let vertex_shader = if matches!(shader, Shader::Panel | Shader::Composite | Shader::Layer) {
        compile_shader(&format!("#define ISLAND_MASK\n{source}"), s!("vs_5_1"))?
    } else {
        compile_shader(source, s!("vs_5_1"))?
    };
    let pixel_shader = compile_pixel_shader(shader)?;
    let root_signature = create_root_signature(device, shader)?;

    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: matches!(shader, Shader::Panel | Shader::Image | Shader::Layer).into(),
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
        Shader::Panel => include_str!("shaders/shell_ps.hlsl"),
        Shader::Blur => include_str!("shaders/backdrop_blur_ps.hlsl"),
        Shader::Image => {
            return compile_shader(include_str!("shaders/image_ps.hlsl"), s!("ps_5_1"));
        }
    };
    compile_shader(&format!("{MASK}\n{shader}"), s!("ps_5_1"))
}

fn create_root_signature(device: &ID3D12Device, shader: Shader) -> Result<ID3D12RootSignature> {
    let textured = !matches!(shader, Shader::Panel);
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
        NumParameters: if textured { 2 } else { 1 },
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: u32::from(textured),
        pStaticSamplers: if textured { &sampler } else { std::ptr::null() },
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
        anyhow::anyhow!("failed to serialize the shell root signature: {message}")
    })?;
    let blob = blob.context("root signature serialization returned no blob")?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    unsafe { device.CreateRootSignature(0, bytes) }
        .context("failed to create the shell root signature")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::SurfaceRect;
    use crate::renderer::shell::ShellLayer;

    #[test]
    fn shell_font_uses_the_native_size_and_scales_overrides() {
        let mut font = None;
        let mut config = UiConfig::default();
        let (_, system_size) = system_ui_font();
        let stack = ShellFont::select(&mut font, &config, 1.0, None).unwrap();
        assert_eq!(
            stack.stack.size_px(),
            crate::renderer::raster_font_px(system_size, 1.0)
        );

        config.font_size = Some(16.0);
        let stack = ShellFont::select(&mut font, &config, 1.5, None).unwrap();
        assert_eq!(stack.stack.size_px(), 24.0);
    }

    #[test]
    fn shaders_compile() {
        compile_shader(include_str!("shaders/shell_vs.hlsl"), s!("vs_5_1"))
            .expect("shell vertex shader");
        compile_pixel_shader(Shader::Panel).expect("shell pixel shader");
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

    #[test]
    fn constants_pack_rect_radii_and_colors() {
        let panel = ShellPanel::solid(
            ShellLayer::Island,
            SurfaceRect {
                x: 10,
                y: 20,
                width: 300,
                height: 200,
            },
            18.0,
            [64, 32, 16],
            1.0,
        )
        .with_border([255, 255, 255], 0.5, 1.0);
        let values = constants(&panel, [0.01, -0.01]);
        assert_eq!(&values[..4], &[10.0, 20.0, 300.0, 200.0]);
        assert_eq!(&values[4..8], &[18.0, 18.0, 18.0, 18.0]);
        assert_eq!(&values[8..10], &[0.01, -0.01]);
        assert_eq!(values[10], 1.0);
        assert!((values[12] - 64.0 / 255.0).abs() < f32::EPSILON);
        // Premultiplied 50% white: alpha byte is round(0.5*255)=128.
        let border = 128.0 / 255.0;
        assert!((values[16] - border).abs() < f32::EPSILON);
        assert!((values[19] - border).abs() < f32::EPSILON);
    }
}
