struct ViewportUniform {
    size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> viewport: ViewportUniform;

@group(0) @binding(1)
var atlas_tex: texture_2d<f32>;

@group(0) @binding(2)
var atlas_sampler: sampler;

struct InstanceInput {
    @location(0) rect: vec4<f32>,  // x0, y0, x1, y1 in pixel space
    @location(1) uv: vec4<f32>,    // u0, v0, u1, v1 in normalized [0, 1]
    @location(2) color: vec4<f32>, // r, g, b, a in [0, 1]
    @location(3) mode: u32,        // 0 = SOLID, 1 = ALPHA_MASK, 2 = COLOR_SPRITE
};

struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) mode: u32,
};

@vertex
fn quad_vs(
    @builtin(vertex_index) vid: u32,
    inst: InstanceInput,
) -> VertexOutput {
    // Two triangles: (0,1,2), (2,1,3) -> 6 vertices per quad
    var corner = vec2<f32>(0.0, 0.0);
    switch vid {
        case 0u: { corner = vec2<f32>(0.0, 0.0); }
        case 1u: { corner = vec2<f32>(1.0, 0.0); }
        case 2u: { corner = vec2<f32>(0.0, 1.0); }
        case 3u: { corner = vec2<f32>(0.0, 1.0); }
        case 4u: { corner = vec2<f32>(1.0, 0.0); }
        default: { corner = vec2<f32>(1.0, 1.0); }
    }

    let px = mix(inst.rect.x, inst.rect.z, corner.x);
    let py = mix(inst.rect.y, inst.rect.w, corner.y);

    let ndc_x = (px / max(viewport.size.x, 1.0)) * 2.0 - 1.0;
    let ndc_y = 1.0 - (py / max(viewport.size.y, 1.0)) * 2.0;

    var out: VertexOutput;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = vec2<f32>(
        mix(inst.uv.x, inst.uv.z, corner.x),
        mix(inst.uv.y, inst.uv.w, corner.y),
    );
    out.color = inst.color;
    out.mode = inst.mode;
    return out;
}

@fragment
fn quad_fs(in: VertexOutput) -> @location(0) vec4<f32> {
    if in.mode == 0u {
        return in.color;
    }
    let texel = textureSample(atlas_tex, atlas_sampler, in.uv);
    if in.mode == 1u {
        if texel.a < 0.5 {
            discard;
        }
        return in.color;
    }
    // mode == 2u: COLOR_SPRITE (pre-rasterized wide CJK / emoji reference glyph)
    if texel.a < 0.5 {
        discard;
    }
    return vec4<f32>(texel.rgb, 1.0);
}

// --- Fullscreen Blit Pass (Retained Rgba8Unorm target -> Desktop Swapchain Surface) ---

struct BlitUniform {
    is_srgb_surface: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0)
var blit_tex: texture_2d<f32>;

@group(0) @binding(1)
var blit_sampler: sampler;

@group(0) @binding(2)
var<uniform> blit_cfg: BlitUniform;

struct BlitOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn blit_vs(@builtin(vertex_index) vid: u32) -> BlitOut {
    var out: BlitOut;
    let x = f32((vid & 1u) << 1u) * 2.0 - 1.0;
    let y = 1.0 - f32(vid & 2u) * 2.0;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    return out;
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

@fragment
fn blit_fs(in: BlitOut) -> @location(0) vec4<f32> {
    let px = textureSample(blit_tex, blit_sampler, in.uv);
    if blit_cfg.is_srgb_surface != 0u {
        return vec4<f32>(
            srgb_to_linear_channel(px.r),
            srgb_to_linear_channel(px.g),
            srgb_to_linear_channel(px.b),
            1.0,
        );
    }
    return vec4<f32>(px.rgb, 1.0);
}
