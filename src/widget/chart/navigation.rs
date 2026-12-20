use iced::{Vector, keyboard, mouse};

pub(super) fn wheel_deltas(delta: mouse::ScrollDelta) -> Option<Vector> {
    let lines = match delta {
        mouse::ScrollDelta::Lines { y, .. } => y,
        mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
    };
    (lines.is_finite() && lines.abs() > f32::EPSILON)
        .then(|| Vector::new(lines / 2.0, lines.clamp(-6.0, 6.0)))
}

pub(super) fn drag_x(dx: f32) -> f32 {
    dx.round() * (0.3 / 9.0)
}

pub(super) fn drag_y(dy: f32) -> f32 {
    dy.round() * 0.1
}

pub(super) fn horizontal_anchor(
    modifiers: keyboard::Modifiers,
    cursor: f32,
    latest: f32,
    width: f32,
) -> f32 {
    if modifiers.intersects(keyboard::Modifiers::COMMAND) {
        cursor.clamp(0.0, width)
    } else if (0.0..=width).contains(&latest) {
        latest
    } else {
        width
    }
}
