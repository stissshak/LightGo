//! Unit tests for reflection: derive, values, paths, errors, JSON, registry.

use lg_ecs::World;
use lg_math::{Quat, Transform, Vec2, Vec3};

use crate::path::{get_path, schema_at, set_path};
use crate::{
    Map, Reflect, ReflectWorldExt, SchemaKind, TypeRegistry, Value, VariantData, from_json, to_json,
};

/// What an AI enemy is doing.
#[derive(Reflect, Debug, Clone, PartialEq)]
enum Mode {
    /// Standing still.
    Idle,
    Hit(i32),
    Move(f32, f32),
    Explode {
        radius: f32,
        delayed: bool,
    },
}

#[derive(Reflect, Debug, Clone, PartialEq, Default)]
struct Inner {
    a: u8,
    label: String,
}

/// A test component with every kind of field.
#[derive(Reflect, Debug, Clone, PartialEq)]
struct Thing {
    /// How fast it goes.
    #[reflect(range(0.0, 10.0))]
    speed: f32,
    #[reflect(readonly)]
    id: u32,
    inner: Inner,
    target: Option<Vec3>,
    waypoints: Vec<Vec2>,
    mode: Mode,
    #[reflect(skip)]
    cache: Vec<u8>,
}

#[derive(Reflect, Debug, Clone, PartialEq, Default)]
#[reflect(default)]
struct Partial {
    x: i32,
    #[reflect(range(-5, 5))]
    y: i64,
}

#[derive(Reflect, Debug, Clone, PartialEq)]
struct Meters(f32);

#[derive(Reflect, Debug, Clone, PartialEq)]
struct Pair(u16, bool);

#[derive(Reflect, Debug, Clone, PartialEq)]
struct Tag;

#[derive(Reflect, Debug, Clone, PartialEq)]
struct Generic<T> {
    value: T,
}

fn thing() -> Thing {
    Thing {
        speed: 1.5,
        id: 7,
        inner: Inner {
            a: 3,
            label: "hi".into(),
        },
        target: Some(Vec3::new(1.0, 2.0, 3.0)),
        waypoints: vec![Vec2::new(0.0, 1.0), Vec2::new(2.0, 3.0)],
        mode: Mode::Explode {
            radius: 2.5,
            delayed: true,
        },
        cache: vec![1, 2, 3],
    }
}

#[test]
fn derive_round_trips_through_value_and_json() {
    let t = thing();
    let v = t.to_value();
    let back = Thing::from_value(&v).unwrap();
    // `cache` is skipped: rebuilt from Default.
    assert_eq!(
        back,
        Thing {
            cache: vec![],
            ..t.clone()
        }
    );

    let json = to_json(&t);
    let back: Thing = from_json(&json).unwrap();
    assert_eq!(back.mode, t.mode);
    assert_eq!(back.target, t.target);
    assert!(!json.contains("cache"));
}

#[test]
fn json_shapes_are_readable() {
    let v = thing().to_value();
    assert_eq!(
        v.to_string(),
        r#"{"speed":1.5,"id":7,"inner":{"a":3,"label":"hi"},"target":{"x":1.0,"y":2.0,"z":3.0},"waypoints":[{"x":0.0,"y":1.0},{"x":2.0,"y":3.0}],"mode":{"Explode":{"radius":2.5,"delayed":true}}}"#
    );
    // f32 values are printed by their shortest form, not 0.10000000149011612.
    assert_eq!(0.1f32.to_value().to_string(), "0.1");
}

#[test]
fn f32_round_trip_is_bit_exact() {
    for x in [
        0.1f32,
        1.0 / 3.0,
        f32::MIN_POSITIVE,
        1e-45,
        123_456.79,
        -0.0,
        f32::MAX,
    ] {
        let v = x.to_value();
        let json = v.to_string();
        let back = f32::from_value(&Value::parse_json(&json).unwrap()).unwrap();
        assert_eq!(back.to_bits(), x.to_bits(), "{x} via {json}");
    }
}

#[test]
fn enums_all_shapes() {
    for m in [
        Mode::Idle,
        Mode::Hit(-3),
        Mode::Move(1.0, 2.0),
        Mode::Explode {
            radius: 1.0,
            delayed: false,
        },
    ] {
        assert_eq!(Mode::from_value(&m.to_value()).unwrap(), m);
    }
    assert_eq!(Mode::Idle.to_value(), Value::from("Idle"));
    assert_eq!(Mode::Hit(4).to_value().to_string(), r#"{"Hit":4}"#);
    assert_eq!(
        Mode::Move(1.0, 2.0).to_value().to_string(),
        r#"{"Move":[1.0,2.0]}"#
    );

    let e = Mode::from_value(&Value::from("Idel")).unwrap_err();
    assert!(e.to_string().contains("did you mean `Idle`"), "{e}");
    let e = Mode::from_value(&Value::from("Hit")).unwrap_err();
    assert!(e.to_string().contains("carries data"), "{e}");
    let e =
        Mode::from_value(&Value::parse_json(r#"{"Explode":{"radius":1}}"#).unwrap()).unwrap_err();
    assert!(e.to_string().contains("missing field(s) `delayed`"), "{e}");
}

#[test]
fn options_and_lists() {
    let mut t = thing();
    t.target = None;
    let v = t.to_value();
    assert_eq!(v.as_map().unwrap().get("target"), Some(&Value::Null));
    assert_eq!(Thing::from_value(&v).unwrap().target, None);

    // Set an Option from None to Some via path.
    set_path(&mut t, "target", Value::parse_json("[4, 5, 6]").unwrap()).unwrap();
    assert_eq!(t.target, Some(Vec3::new(4.0, 5.0, 6.0)));
    // Going into a None is an error that says what to do instead.
    t.target = None;
    let e = set_path(&mut t, "target.x", Value::Float(1.0)).unwrap_err();
    assert!(e.to_string().contains("set the whole field instead"), "{e}");

    // List index paths, both syntaxes.
    set_path(&mut t, "waypoints[1].y", Value::Float(9.0)).unwrap();
    assert_eq!(t.waypoints[1].y, 9.0);
    assert_eq!(get_path(&t, "waypoints.1.y").unwrap(), Value::Float(9.0));
    let e = set_path(&mut t, "waypoints[5].y", Value::Float(9.0)).unwrap_err();
    assert!(e.to_string().contains("out of bounds"), "{e}");
}

#[test]
fn path_get_and_set_nested() {
    let mut t = thing();
    assert_eq!(get_path(&t, "inner.label").unwrap(), Value::from("hi"));
    assert_eq!(
        get_path(&t, "mode.Explode.radius").unwrap(),
        Value::Float(2.5)
    );
    let old = set_path(&mut t, "inner.a", Value::Int(42)).unwrap();
    assert_eq!(old, Value::Int(3));
    assert_eq!(t.inner.a, 42);
    // Skipped fields survive path writes (apply, not rebuild).
    assert_eq!(t.cache, vec![1, 2, 3]);
    set_path(&mut t, "mode.Explode.radius", Value::Int(7)).unwrap();
    assert_eq!(
        t.mode,
        Mode::Explode {
            radius: 7.0,
            delayed: true
        }
    );
    // Whole-value path.
    set_path(&mut t, "mode", Value::from("Idle")).unwrap();
    assert_eq!(t.mode, Mode::Idle);
}

#[test]
fn type_errors_are_precise_and_atomic() {
    let mut t = thing();
    let before = t.clone();

    let e = set_path(&mut t, "inner.a", Value::from("three")).unwrap_err();
    assert_eq!(e.path(), "inner.a");
    assert_eq!(
        e.to_string(),
        "at `inner.a`: expected an integer (u8), found string \"three\""
    );

    let e = set_path(&mut t, "inner.a", Value::Int(300)).unwrap_err();
    assert!(
        e.to_string().contains("out of range for u8 (0..=255)"),
        "{e}"
    );

    let e = set_path(&mut t, "inner.b", Value::Int(1)).unwrap_err();
    assert!(e.to_string().contains("no field `b`"), "{e}");

    let e = set_path(&mut t, "speed", Value::Float(11.0)).unwrap_err();
    assert_eq!(e.to_string(), "at `speed`: value 11 is out of range 0..=10");

    let e = set_path(&mut t, "id", Value::Int(8)).unwrap_err();
    assert!(e.to_string().contains("read-only"), "{e}");
    // Read-only also holds when a parent value is replaced wholesale.
    let mut whole = t.to_value();
    whole.as_map().unwrap();
    if let Value::Map(m) = &mut whole {
        m.insert("id", Value::Int(99));
    }
    let e = set_path(&mut t, "", whole).unwrap_err();
    assert!(e.to_string().contains("read-only"), "{e}");

    let e = Thing::from_value(&Value::parse_json(r#"{"speed": 1}"#).unwrap()).unwrap_err();
    assert!(
        e.to_string().contains("missing field(s) `id`, `inner`"),
        "{e}"
    );

    let e =
        Inner::from_value(&Value::parse_json(r#"{"a": 1, "lable": "x"}"#).unwrap()).unwrap_err();
    assert!(
        e.to_string()
            .contains("unknown field `lable` on Inner (did you mean `label`?)"),
        "{e}"
    );

    assert_eq!(t, before, "failed writes must not change anything");
}

#[test]
fn ints_accept_whole_floats_only() {
    assert_eq!(u32::from_value(&Value::Float(3.0)).unwrap(), 3);
    assert!(u32::from_value(&Value::Float(3.5)).is_err());
    assert!(u32::from_value(&Value::Int(-1)).is_err());
    assert_eq!(u64::MAX.to_value(), Value::Float(u64::MAX as f64));
}

#[test]
fn reflect_default_allows_partial_objects() {
    let p = Partial::from_value(&Value::parse_json(r#"{"y": 2}"#).unwrap()).unwrap();
    assert_eq!(p, Partial { x: 0, y: 2 });
    assert!(Partial::from_value(&Value::parse_json(r#"{"y": 6}"#).unwrap()).is_err());
    match Partial::schema().kind {
        SchemaKind::Struct { partial, .. } => assert!(partial),
        _ => panic!(),
    }
}

#[test]
fn newtype_tuple_unit_generic() {
    assert_eq!(Meters(2.0).to_value(), Value::Float(2.0));
    assert_eq!(Meters::from_value(&Value::Int(3)).unwrap(), Meters(3.0));
    assert_eq!(Meters::schema().kind, SchemaKind::Float { bits: 32 });

    assert_eq!(Pair(1, true).to_value().to_string(), "[1,true]");
    assert_eq!(
        Pair::from_value(&Pair(1, true).to_value()).unwrap(),
        Pair(1, true)
    );
    assert!(Pair::from_value(&Value::parse_json("[1]").unwrap()).is_err());

    assert_eq!(Tag.to_value().to_string(), "{}");
    assert_eq!(Tag::from_value(&Value::Null).unwrap(), Tag);

    let g = Generic { value: 5u8 };
    assert_eq!(Generic::<u8>::from_value(&g.to_value()).unwrap(), g);
}

#[test]
fn glam_and_transform() {
    let t = Transform {
        translation: Vec3::new(1.0, 2.0, 3.0),
        rotation: Quat::from_rotation_y(0.5),
        scale: Vec3::ONE,
    };
    assert_eq!(Transform::from_value(&t.to_value()).unwrap(), t);
    // Partial Transform + array shorthand.
    let p = Transform::from_value(&Value::parse_json(r#"{"translation": [0, 1, 0]}"#).unwrap())
        .unwrap();
    assert_eq!(p, Transform::from_translation(Vec3::Y));
    // Partial vector patch.
    let mut t2 = t;
    crate::path::apply_checked(
        &mut t2,
        &Value::parse_json(r#"{"translation": {"y": 9}}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(t2.translation, Vec3::new(1.0, 9.0, 3.0));
    let e = Vec3::from_value(&Value::parse_json(r#"{"x": 1, "y": 2}"#).unwrap()).unwrap_err();
    assert!(e.to_string().contains("missing field(s) `z`"), "{e}");
    let e = Quat::from_value(&Value::parse_json("[1, 2]").unwrap()).unwrap_err();
    assert!(e.to_string().contains("for Quat"), "{e}");
}

#[test]
fn schema_has_docs_attrs_and_json_schema() {
    let s = Thing::schema();
    assert_eq!(s.name, "Thing");
    assert_eq!(
        s.docs.as_deref(),
        Some("A test component with every kind of field.")
    );
    let speed = s.field("speed").unwrap();
    assert_eq!(speed.docs.as_deref(), Some("How fast it goes."));
    assert_eq!(speed.range.unwrap().max, 10.0);
    assert!(s.field("id").unwrap().readonly);
    assert!(
        s.field("cache").is_none(),
        "skipped fields are not in the schema"
    );

    let (leaf, field) = schema_at(&s, "inner.label").unwrap();
    assert_eq!(leaf.kind, SchemaKind::String);
    assert_eq!(field.unwrap().name, "label");
    let (leaf, _) = schema_at(&s, "target.x").unwrap();
    assert_eq!(leaf.name, "f32");
    let (leaf, _) = schema_at(&s, "mode.Hit").unwrap();
    assert_eq!(leaf.name, "i32");
    assert!(schema_at(&s, "inner.nope").is_err());

    match &Mode::schema().kind {
        SchemaKind::Enum { variants } => {
            assert_eq!(variants[0].docs.as_deref(), Some("Standing still."));
            assert_eq!(variants[0].data, VariantData::Unit);
        }
        _ => panic!(),
    }

    let js = s.to_json_schema();
    assert_eq!(js["type"], "object");
    assert_eq!(js["properties"]["speed"]["maximum"], 10.0);
    assert_eq!(
        js["properties"]["speed"]["description"],
        "How fast it goes."
    );
    assert_eq!(js["properties"]["id"]["readOnly"], true);
    assert_eq!(
        js["properties"]["inner"]["properties"]["a"]["maximum"],
        255.0
    );
    assert_eq!(js["required"].as_array().unwrap().len(), 6);
    assert!(js["properties"]["target"]["anyOf"].is_array());
}

#[test]
fn value_serde_keeps_order_and_number_kinds() {
    let v = Value::parse_json(r#"{"z": 1, "a": 2.5, "m": [true, null, "s"]}"#).unwrap();
    let keys: Vec<&str> = v.as_map().unwrap().keys().collect();
    assert_eq!(keys, ["z", "a", "m"]);
    assert_eq!(v.as_map().unwrap().get("z"), Some(&Value::Int(1)));
    assert_eq!(v.as_map().unwrap().get("a"), Some(&Value::Float(2.5)));
    // serde_json::Value sorts keys; our Map equality ignores order, so this still holds.
    assert_eq!(Value::from_json(&v.to_json()), v);
    assert_eq!(v.to_string(), r#"{"z":1,"a":2.5,"m":[true,null,"s"]}"#);
    let mut m = Map::new();
    m.insert("k", 1i64);
    m.insert("k", 2i64);
    assert_eq!(m.len(), 1);
}

#[derive(Reflect, Debug, Clone, PartialEq)]
struct Health {
    #[reflect(range(0, 100))]
    hp: i32,
}

#[test]
fn registry_insert_read_patch_remove() {
    let mut world = World::new();
    world.register_component::<Health>();
    world.register_component::<Transform>();
    let e = world.spawn(());

    world
        .reflect_insert(e, "Health", &Value::parse_json(r#"{"hp": 50}"#).unwrap())
        .unwrap();
    assert_eq!(world.get::<Health>(e), Some(&Health { hp: 50 }));
    assert_eq!(
        world.reflect_get(e, "Health").unwrap().to_string(),
        r#"{"hp":50}"#
    );

    let reg = world.registry().unwrap().clone();
    let health = reg.get("Health").unwrap().clone();
    assert_eq!(
        health
            .set_path(&mut world, e, "hp", Value::Int(70))
            .unwrap(),
        Value::Int(50)
    );
    assert!(
        health
            .set_path(&mut world, e, "hp", Value::Int(170))
            .is_err()
    );
    assert_eq!(world.get::<Health>(e).unwrap().hp, 70);
    assert_eq!(health.get_path(&world, e, "hp").unwrap(), Value::Int(70));

    let comps = reg.components_of(&world, e).unwrap();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0].0, "Health");

    world.insert(e, 5u64); // not registered
    assert_eq!(reg.unreflected_of(&world, e), vec!["u64"]);

    let e2 = world.spawn(());
    let err = world
        .reflect_insert(e2, "Transfrom", &Value::Null)
        .unwrap_err();
    assert!(
        err.to_string().contains("did you mean `Transform`"),
        "{err}"
    );
    let err = world
        .reflect_insert(e2, "Health", &Value::parse_json(r#"{"hp": "x"}"#).unwrap())
        .unwrap_err();
    assert!(err.to_string().contains("at `hp`"), "{err}");
    assert!(
        !world.contains::<Health>(e2),
        "failed insert changes nothing"
    );

    assert!(health.remove(&mut world, e));
    assert!(!health.contains(&world, e));
    assert!(!health.remove(&mut world, e));
}

#[test]
#[should_panic(expected = "already registered")]
fn registry_rejects_name_clash() {
    mod other {
        #[derive(crate::Reflect, Clone)]
        pub struct Health;
    }
    let mut r = TypeRegistry::new();
    r.register::<Health>();
    r.register::<Health>(); // same type: fine
    r.register::<other::Health>();
}

#[test]
fn quat_accepts_yaw_pitch_roll_and_ignores_euler_helper() {
    let q = Quat::from_value(&Value::parse_json(r#"{"yaw_pitch_roll_deg": [90, 0, 0]}"#).unwrap())
        .unwrap();
    let expected = crate::rotation::quat_from_yaw_pitch_roll_deg(90.0, 0.0, 0.0);
    assert!(q.abs_diff_eq(expected, 1e-6), "{q}");

    // Through a Transform path write, too.
    let mut t = Transform::IDENTITY;
    set_path(
        &mut t,
        "rotation",
        Value::parse_json(r#"{"yaw_pitch_roll_deg": [0, 0, 45]}"#).unwrap(),
    )
    .unwrap();
    assert!(t.rotation.abs_diff_eq(
        crate::rotation::quat_from_yaw_pitch_roll_deg(0.0, 0.0, 45.0),
        1e-6
    ));

    // Output helper: added by schema, accepted (and ignored) on input.
    let mut v = t.to_value();
    crate::rotation::add_euler_helpers(&Transform::schema(), &mut v);
    let rot = v.as_map().unwrap().get("rotation").unwrap().clone();
    let euler = rot.as_map().unwrap().get("euler_deg").unwrap().clone();
    assert_eq!(euler.to_string(), "[0.0,0.0,45.0]");
    assert_eq!(
        Transform::from_value(&v).unwrap(),
        t,
        "helper is ignored on input"
    );

    // Mixing forms is an error with a clear message; bad shapes say where.
    let e = Quat::from_value(
        &Value::parse_json(r#"{"yaw_pitch_roll_deg": [1, 2, 3], "w": 1}"#).unwrap(),
    )
    .unwrap_err();
    assert!(e.to_string().contains("cannot be combined with `w`"), "{e}");
    let e = Quat::from_value(&Value::parse_json(r#"{"yaw_pitch_roll_deg": [1, 2]}"#).unwrap())
        .unwrap_err();
    assert!(e.to_string().contains("yaw_pitch_roll_deg"), "{e}");
}

#[test]
fn registry_resources_get_patch_set_path() {
    let mut world = World::new();
    world.registry_mut().register_resource::<Health>();
    let reg = world.registry().unwrap().clone();
    let h = reg.resource("Health").unwrap().clone();
    assert!(h.get(&world).is_none(), "registered but not inserted");
    assert!(h.patch(&mut world, &Value::Map(Map::new())).is_err());

    world.insert_resource(Health { hp: 10 });
    assert_eq!(h.get(&world).unwrap().to_string(), r#"{"hp":10}"#);
    assert_eq!(
        h.set_path(&mut world, "hp", Value::Int(20)).unwrap(),
        Value::Int(10)
    );
    assert!(h.set_path(&mut world, "hp", Value::Int(999)).is_err());
    h.patch(&mut world, &Value::parse_json(r#"{"hp": 30}"#).unwrap())
        .unwrap();
    assert_eq!(world.resource::<Health>(), Some(&Health { hp: 30 }));
    assert_eq!(h.get_path(&world, "hp").unwrap(), Value::Int(30));

    let Err(err) = reg.resource_or_err("Helth") else {
        panic!("expected an error")
    };
    assert!(err.to_string().contains("did you mean `Health`"), "{err}");
    assert_eq!(reg.resources().count(), 1);
    assert_eq!(reg.len(), 0, "resources are a separate namespace");
}
