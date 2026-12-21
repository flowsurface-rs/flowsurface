// Camera/Params + shared helpers come from common.wgsl

struct VertexInput {
    @location(0) local_pos: vec2<f32>,
};

struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(1) @binding(0)
var heatmap_rg: texture_2d<u32>;

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.pos = vec4<f32>(input.local_pos * 2.0, 0.0, 1.0);
    out.uv = input.local_pos + vec2<f32>(0.5, 0.5);
    return out;
}

fn sample_column(bucket: i32, yi: i32) -> vec4<f32> {
    let mask = i32(params.heatmap_tex.z);
    if (bucket < -mask) {
        return vec4<f32>(0.0);
    }

    let xi = (i32(params.heatmap_map.w) + bucket) & mask;
    let qty = vec2<f32>(textureLoad(heatmap_rg, vec2<i32>(xi, yi), 0).xy) * params.heatmap_tex.w;
    let t = saturate(qty / max(params.depth.x, 1e-12));
    let alpha = select(
        vec2<f32>(0.0),
        params.depth.y + t * (params.depth.z - params.depth.y),
        qty > vec2<f32>(0.0),
    );

    let ask = alpha.y;
    let bid = alpha.x * (1.0 - ask);
    return vec4<f32>(params.ask_rgb.xyz * ask + params.bid_rgb.xyz * bid, ask + bid);
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let viewport = camera.viewport_px;

    let screen_xy = input.uv * viewport;
    let chart = screen_to_chart(screen_xy);

    if (chart.x > 0.0) {
        return vec4<f32>(0.0);
    }

    let col_w = max(params.grid.x, 1e-12);
    let row_h = max(params.grid.y, 1e-12);
    let steps_per = max(params.grid.z, 1.0);
    let steps_per_i = max(i32(round(steps_per)), 1);

    let tex_w_u = u32(params.heatmap_tex.x);
    let tex_h_u = u32(params.heatmap_tex.y);
    if (tex_w_u < 1u || tex_h_u < 1u) {
        return vec4<f32>(0.0);
    }

    let steps_at_y = i32(floor(-chart.y / row_h));
    let y_bin_rel = steps_at_y / steps_per_i;
    let y_start_bin = i32(params.heatmap_map.y);
    let yi = y_bin_rel - y_start_bin;
    if (yi < 0 || u32(yi) >= tex_h_u) {
        return vec4<f32>(0.0);
    }

    // Cap the footprint at one bucket so only the nearest edge can contribute.
    let width = max(col_w * camera.pixel_ratio, 1.0);
    let u = params.origin.x + chart.x / col_w;
    let phase = fract(u);
    let weight = max(0.5 - min(phase, 1.0 - phase) * width, 0.0);
    let bucket = i32(floor(u)) - i32(params.heatmap_map.x);
    let current = min(bucket, 0);
    let neighbor = min(bucket + select(-1, 1, phase >= 0.5), 0);

    var sampled = sample_column(current, yi);
    if (weight > 0.0 && current != neighbor) {
        sampled = mix(sampled, sample_column(neighbor, yi), weight);
    }

    let row = -chart.y / (row_h * steps_per);
    let distance = abs(fract(row) * 2.0 - 1.0);
    let fade = fade_factor(chart.x) * row_opacity(distance);
    return sampled * fade;
}
