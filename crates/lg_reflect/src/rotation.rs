//! Human-friendly rotations for tools: yaw/pitch/roll in degrees <-> quaternions.
//!
//! The engine stores rotations as quaternions (`x, y, z, w`): compact, no gimbal lock,
//! cheap to combine. But nobody (human or LLM) can *write* "turn 90 degrees left" as a
//! quaternion without doing trigonometry by hand. So tool input may use
//!
//! ```json
//! {"yaw_pitch_roll_deg": [90, 0, 0]}
//! ```
//!
//! wherever a `Quat` is expected, and tool output can carry a read-only
//! `"euler_deg": [yaw, pitch, roll]` next to `x, y, z, w` (see [`add_euler_helpers`]).
//!
//! Convention (matches the player camera in `lg_engine`): +Y is up, the camera looks
//! down -Z. **Yaw** turns around +Y (positive = turn left, counter-clockwise seen from
//! above), **pitch** around the (yawed) +X axis (positive = look up), **roll** around the
//! (yawed, pitched) -Z/+Z view axis. In glam terms: `Quat::from_euler(EulerRot::YXZ, ..)`.
//!
//! Why std trig is OK here: `lg_engine`'s clippy guard forbids `sin`/`cos` because the
//! *simulation* must give bit-identical results on every OS. This is editor/tool input:
//! it runs once per command, on one machine, and the resulting quaternion is then stored
//! and replicated exactly. A last-bit difference between OSes in what "90 degrees" means
//! is harmless.

use lg_math::{EulerRot, Quat};

use crate::schema::{Schema, SchemaKind};
use crate::value::{Map, Value};

/// Key accepted on input wherever a `Quat` is expected.
pub const YPR_INPUT_KEY: &str = "yaw_pitch_roll_deg";
/// Read-only key added to `Quat` objects in tool output.
pub const EULER_OUTPUT_KEY: &str = "euler_deg";

/// `[yaw, pitch, roll]` in degrees to a unit quaternion. See the module docs for axes.
#[must_use]
pub fn quat_from_yaw_pitch_roll_deg(yaw: f32, pitch: f32, roll: f32) -> Quat {
    Quat::from_euler(
        EulerRot::YXZ,
        yaw.to_radians(),
        pitch.to_radians(),
        roll.to_radians(),
    )
}

/// The inverse of [`quat_from_yaw_pitch_roll_deg`] (normalizes first, so slightly
/// non-unit quaternions still give sensible angles).
#[must_use]
pub fn quat_to_yaw_pitch_roll_deg(q: Quat) -> [f32; 3] {
    let q = if q.length_squared() > 0.0 {
        q.normalize()
    } else {
        Quat::IDENTITY
    };
    let (y, p, r) = q.to_euler(EulerRot::YXZ);
    [y.to_degrees(), p.to_degrees(), r.to_degrees()]
}

/// Round for display: 3 decimals is far below anything visible, and `90` reads better
/// than `89.99999237060547`. `+ 0.0` turns `-0.0` into `0.0` (IEEE: -0 + +0 = +0).
fn round3(v: f32) -> f64 {
    (f64::from(v) * 1000.0).round() / 1000.0 + 0.0
}

/// Add `"euler_deg": [yaw, pitch, roll]` to every `Quat` inside `value`, using `schema`
/// (the schema of the type `value` was produced from) to find them. Output-only sugar:
/// `Quat` input accepts and ignores the key, so a value read with helpers can be sent
/// back unchanged.
///
/// Schema-driven rather than "any object with x, y, z, w" so a `Vec4` is never mistaken
/// for a rotation.
pub fn add_euler_helpers(schema: &Schema, value: &mut Value) {
    match (&schema.kind, value) {
        (SchemaKind::Struct { .. }, Value::Map(map)) if schema.name == "Quat" => {
            if let Some(q) = quat_from_map(map) {
                let [y, p, r] = quat_to_yaw_pitch_roll_deg(q);
                map.insert(
                    EULER_OUTPUT_KEY,
                    Value::List(vec![
                        Value::Float(round3(y)),
                        Value::Float(round3(p)),
                        Value::Float(round3(r)),
                    ]),
                );
            }
        }
        (SchemaKind::Struct { fields, .. }, Value::Map(map)) => {
            for f in fields {
                if let Some(v) = map.get_mut(&f.name) {
                    add_euler_helpers(&f.schema, v);
                }
            }
        }
        (SchemaKind::Option { some }, v) if *v != Value::Null => add_euler_helpers(some, v),
        (SchemaKind::List { item }, Value::List(items)) => {
            for v in items {
                add_euler_helpers(item, v);
            }
        }
        (SchemaKind::Tuple { items }, Value::List(values)) => {
            for (s, v) in items.iter().zip(values) {
                add_euler_helpers(s, v);
            }
        }
        // Enums with Quat payloads don't exist in the engine; not worth the code.
        _ => {}
    }
}

fn quat_from_map(map: &Map) -> Option<Quat> {
    let get = |k: &str| map.get(k).and_then(Value::as_f64).map(|v| v as f32);
    Some(Quat::from_xyzw(get("x")?, get("y")?, get("z")?, get("w")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ypr_round_trip_and_axes() {
        // Yaw 90: looking down -Z turns to looking down -X (turned left).
        let q = quat_from_yaw_pitch_roll_deg(90.0, 0.0, 0.0);
        let fwd = q * lg_math::Vec3::NEG_Z;
        assert!((fwd - lg_math::Vec3::NEG_X).length() < 1e-6, "{fwd}");
        // Pitch +30 looks up.
        let up = quat_from_yaw_pitch_roll_deg(0.0, 30.0, 0.0) * lg_math::Vec3::NEG_Z;
        assert!(up.y > 0.49 && up.y < 0.51, "{up}");
        for ypr in [[10.0, 20.0, 30.0], [-170.0, 45.0, 0.0], [0.0, -80.0, 15.0]] {
            let back = quat_to_yaw_pitch_roll_deg(quat_from_yaw_pitch_roll_deg(
                ypr[0], ypr[1], ypr[2],
            ));
            for (a, b) in ypr.iter().zip(back) {
                assert!((a - b).abs() < 1e-3, "{ypr:?} -> {back:?}");
            }
        }
    }
}
