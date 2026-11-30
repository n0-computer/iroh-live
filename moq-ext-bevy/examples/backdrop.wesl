// The backdrop of the room example: a dark gradient with two soft lights that
// drift slowly behind the tiles.

import bevy_pbr::render::forward_io::VertexOutput;
import bevy_pbr::render::mesh_view_bindings::globals;

@fragment
fn fragment(in: VertexOutput) -> @location(0) vec4<f32> {
    // World units over the view's half height, so the lights stay round.
    let p = in.world_position.xy / 4.5;
    let t = globals.time * 0.06;
    // Each light's offset from its slowly drifting center.
    let a = p - vec2(-0.9 + 0.25 * sin(t * 1.3), 0.3 + 0.15 * cos(t * 0.9));
    let b = p - vec2(0.9 + 0.25 * cos(t * 1.1), -0.3 + 0.15 * sin(t * 1.7));
    let base = mix(vec3(0.010, 0.010, 0.018), vec3(0.020, 0.016, 0.035), p.y * 0.5 + 0.5);
    let lights = exp(-1.2 * dot(a, a)) * vec3(0.060, 0.025, 0.110)
        + exp(-1.5 * dot(b, b)) * vec3(0.010, 0.050, 0.090);
    return vec4(base + lights, 1.0);
}
