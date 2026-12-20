struct VertexInput {
    @location(0) local_pos: vec2<f32>,
    @location(1) position: vec2<f32>,
    @location(2) size: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) x0_bin: i32,
    @location(5) x1_bin_excl: i32,
    @location(6) x_layout: u32,
    @location(7) fade_mode: u32, // 0=fade, 1=skip
    @location(8) subpx_alpha: f32,
};

struct VertexOutput {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) chart_x: f32,
    @location(2) fade_mode: u32,
    @location(3) subpx_alpha: f32,
    @location(4) pixel_y: f32,
    @location(5) @interpolate(flat) coverage_x: vec3<f32>,
    @location(6) @interpolate(flat) coverage_y: vec3<f32>,
    @location(7) @interpolate(flat) coverage_mode: u32,
    @location(8) row_y: f32,
};

const X_VOLUME_PROFILE: u32 = 0u;
const X_VOLUME_BAR: u32 = 1u;
const X_INDICATOR_PAIR: u32 = 2u;
const X_DEPTH_PROFILE: u32 = 3u;
const X_PIXEL_BAR: u32 = 4u;

const VOLUME_DELTA_TINT_TO_WHITE: f32 = 0.12;

const SUBPX_PERCEPTUAL_GAMMA: f32 = 0.8;
const SUBPX_VIS_FLOOR: f32 = 0.1;

fn subpx_visibility(alpha: f32) -> f32 {
    let x = clamp(alpha, 0.0, 1.0);
    if (x <= 0.0) {
        return 0.0;
    }

    let lifted = pow(x, SUBPX_PERCEPTUAL_GAMMA);
    return max(lifted, SUBPX_VIS_FLOOR);
}

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    var chart_pos: vec2<f32>;
    var out: VertexOutput;
    var subpx_alpha = clamp(input.subpx_alpha, 0.0, 1.0);

    let col_w = params.grid.x;
    let now_bucket_rel_f = params.origin.x;

    let volume_min_w_px = params.origin.y;
    let volume_gap_frac = params.origin.z;
    let volume_x_shift_bucket = params.origin.w;

    let paired = input.x_layout == X_INDICATOR_PAIR;
    let volume = input.x_layout == X_VOLUME_BAR;

    if input.x_layout == X_VOLUME_PROFILE || input.x_layout == X_DEPTH_PROFILE {
        chart_pos = input.position + input.local_pos * input.size;
        if input.x_layout == X_VOLUME_PROFILE {
            // Cached profile bars follow the viewport during resize.
            let width = input.size.x * camera.viewport_px.x;
            let left = camera.center_px.x + (input.position.x - 0.5) * camera.viewport_px.x;
            chart_pos.x = left + (input.local_pos.x + 0.5) * max(width, 1.0);
            subpx_alpha = min(width, 1.0);
        }
        out.pos = chart_to_clip(chart_pos);
        out.row_y = input.local_pos.y * 2.0;
        out.coverage_mode = input.x_layout;
    } else {
        let start = f32(input.x0_bin) + volume_x_shift_bucket;
        let end_excl = f32(input.x1_bin_excl) + volume_x_shift_bucket;

        let end = min(end_excl, now_bucket_rel_f);

        let x0 = bucket_rel_to_chart_x(start, now_bucket_rel_f, col_w);
        let x1 = bucket_rel_to_chart_x(end, now_bucket_rel_f, col_w);

        let ratio = max(camera.pixel_ratio, 1e-6);
        let origin = camera.origin_x;
        let viewport = camera.viewport_px;

        var left = min(x0, x1);
        var right = max(x0, x1);

        if volume {
            let gap = max((right - left) * volume_gap_frac, 1.0 / ratio);
            let width = max(right - left - gap, volume_min_w_px);
            let center = (left + right) * 0.5;
            left = center - width * 0.5;
            right = center + width * 0.5;
        }

        let left_pixel = ((left - camera.center_px.x) + viewport.x * 0.5 + origin) * ratio;
        let right_pixel = ((right - camera.center_px.x) + viewport.x * 0.5 + origin) * ratio;
        let body_end = max(left_pixel, right_pixel - select(1.0, 0.0, volume));
        let midpoint = select(body_end, (left_pixel + body_end) * 0.5, paired);
        let pixels_per_unit = select(params.grid.y, 1.0, volume);
        let bottom = ((input.position.y * pixels_per_unit - camera.center_px.y) + viewport.y * 0.5) * ratio;
        let tops = vec2<f32>(bottom) - input.size * pixels_per_unit * ratio;

        // Expand by half a pixel so every pixel touched by either rectangle gets a fragment.
        let pixel_x = mix(left_pixel - 0.5, body_end + 0.5, input.local_pos.x + 0.5);
        let pixel_y = mix(min(tops.x, tops.y) - 0.5, bottom + 0.5, input.local_pos.y + 0.5);
        let screen_x = pixel_x / ratio - origin;
        let screen_y = pixel_y / ratio;

        out.pos = vec4<f32>(
            (screen_x / viewport.x - 0.5) * 2.0,
            (0.5 - screen_y / viewport.y) * 2.0,
            0.0, 1.0,
        );

        out.pixel_y = pixel_y;
        out.coverage_x = vec3<f32>(left_pixel, midpoint, body_end);
        out.coverage_y = vec3<f32>(tops, bottom);
        out.coverage_mode = input.x_layout;

        chart_pos = vec2<f32>(
            (screen_x - viewport.x * 0.5) + camera.center_px.x,
            (screen_y - viewport.y * 0.5) + camera.center_px.y,
        );
    }

    out.color = input.color;
    out.chart_x = chart_pos.x;
    out.fade_mode = input.fade_mode;
    out.subpx_alpha = subpx_alpha;

    return out;
}

fn pixel_overlap(start: f32, end: f32, center: f32) -> f32 {
    return max(0.0, min(end, center + 0.5) - max(start, center - 0.5));
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    if input.coverage_mode != X_VOLUME_PROFILE && input.coverage_mode != X_DEPTH_PROFILE {
        let primary_coverage = pixel_overlap(input.coverage_x.x, input.coverage_x.y, input.pos.x)
            * pixel_overlap(input.coverage_y.x, input.coverage_y.z, input.pixel_y);
        var alpha: f32;
        var premultiplied: vec3<f32>;

        if input.coverage_mode == X_VOLUME_BAR {
            let delta_coverage = pixel_overlap(input.coverage_x.x, input.coverage_x.z, input.pos.x)
                * pixel_overlap(input.coverage_y.y, input.coverage_y.z, input.pixel_y);

            let fade = select(fade_factor(input.chart_x), 1.0, input.fade_mode != 0u);
            let base_alpha = input.color.a * fade;
            let delta_alpha = fade;
            let delta_color = mix(input.color.rgb, vec3<f32>(1.0), VOLUME_DELTA_TINT_TO_WHITE);

            // Integrate the overlay over its actual area, rather than alpha blending two filtered edges.
            premultiplied = input.color.rgb * base_alpha * (primary_coverage - delta_alpha * delta_coverage)
                + delta_color * delta_alpha * delta_coverage;
            alpha = base_alpha * primary_coverage + delta_alpha * delta_coverage * (1.0 - base_alpha);
        } else {
            let ask_coverage = pixel_overlap(input.coverage_x.y, input.coverage_x.z, input.pos.x)
                * pixel_overlap(input.coverage_y.y, input.coverage_y.z, input.pixel_y);
            let bid_weight = primary_coverage * input.color.a;
            let ask_weight = ask_coverage * params.ask_rgb.a;

            alpha = bid_weight + ask_weight;

            // Combine both disjoint areas before alpha blending to avoid a dark shared edge.
            premultiplied = input.color.rgb * bid_weight + params.ask_rgb.rgb * ask_weight;
        }

        if alpha > 0.0 {
            return vec4<f32>(premultiplied / alpha, clamp(alpha, 0.0, 1.0));
        }

        return vec4<f32>(0.0);
    }

    let fade = select(fade_factor(input.chart_x), 1.0, input.fade_mode != 0u);
    let visibility = fade * subpx_visibility(input.subpx_alpha) * row_opacity(abs(input.row_y));
    return vec4<f32>(input.color.rgb, input.color.a * visibility);
}
