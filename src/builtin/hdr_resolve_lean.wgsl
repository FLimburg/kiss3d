// Lean HDR resolve for the rasterization pipeline.
//
// Used instead of `hdr_tonemap.wgsl` when that pass would only clamp the scene and
// gamma-encode it: tonemap operator `None`, exposure 1, neutral color grading, no bloom
// and no auto-exposure. The result is the same as the full pass up to float rounding,
// but it skips the bloom texture, the color grading and the operator selection, which
// costs several milliseconds per 1024x600 frame on a Raspberry Pi 4.
//
// The scene texture is read with `textureLoad` at the pixel being drawn, which is the
// exact texel the full pass samples: the HDR film and the output have the same size.

struct LeanUniforms {
    // x: 1.0 writes alpha = 1.0 to the output, else the HDR scene alpha is forwarded.
    flags: vec4<f32>,
};

@group(0) @binding(0) var t_scene: texture_2d<f32>;
@group(0) @binding(1) var<uniform> u: LeanUniforms;

@vertex
fn vs_main(@location(0) position: vec2<f32>) -> @builtin(position) vec4<f32> {
    return vec4<f32>(position, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let scene = textureLoad(t_scene, vec2<i32>(frag.xy), 0);
    // Same encoding as `apply_tonemap` with operator None.
    let rgb = pow(clamp(scene.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / 2.2));
    let a = select(scene.a, 1.0, u.flags.x > 0.5);
    return vec4<f32>(rgb, a);
}
