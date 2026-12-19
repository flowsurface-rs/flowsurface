struct Camera {
    center_px: vec2<f32>,
    viewport_px: vec2<f32>,
    pixel_ratio: f32,
    origin_x: f32,
};
@group(0) @binding(0)
var<uniform> camera: Camera;

struct Params {
    depth: vec4<f32>,
    bid_rgb: vec4<f32>,
    ask_rgb: vec4<f32>,
    grid: vec4<f32>,
    origin: vec4<f32>,
    heatmap_map: vec4<f32>,
    heatmap_tex: vec4<f32>,
    fade: vec4<f32>, // (x_left, width, alpha_min, alpha_max)
};
@group(0) @binding(1)
var<uniform> params: Params;

fn chart_to_clip(chart_pos: vec2<f32>) -> vec4<f32> {
    let center = camera.center_px;
    let viewport = camera.viewport_px;

    let view = (chart_pos - center);
    let ndc_x = view.x / (viewport.x * 0.5);
    let ndc_y = -view.y / (viewport.y * 0.5);
    return vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
}

fn screen_to_chart(screen_xy: vec2<f32>) -> vec2<f32> {
    let center = camera.center_px;
    let viewport = camera.viewport_px;

    let view_px = screen_xy - 0.5 * viewport;

    return vec2<f32>(
        center.x + (view_px.x),
        center.y - (view_px.y),
    );
}

fn bucket_rel_to_chart_x(bucket_rel: f32, now_bucket_rel_f: f32, col_w: f32) -> f32 {
    return -((now_bucket_rel_f - bucket_rel) * col_w);
}

fn fade_factor(chart_x: f32) -> f32 {
    let x0 = params.fade.x;
    let w = max(params.fade.y, 1e-6);
    let t = clamp((chart_x - x0) / w, 0.0, 1.0);

    var s = smoothstep(0.0, 1.0, t);
    s = s * s;

    return params.fade.z + s * (params.fade.w - params.fade.z);
}