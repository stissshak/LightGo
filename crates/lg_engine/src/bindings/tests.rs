use lg_core::Tick;
use serde_json::json;

use super::*;
use crate::{Buttons, InputMapper, PlayerInput};

fn from_section(section: Value) -> Bindings {
    Bindings::from_settings_text(&json!({ "bindings": section }).to_string())
}

/// The names bound to `id`.
fn names_of<'a>(b: &'a Bindings, id: &str) -> Vec<&'a str> {
    b.inputs_of(id).iter().map(|i| i.name).collect()
}

/// The frame input while exactly `down` is down.
fn frame(b: &Bindings, down: &[&str]) -> FrameInput {
    b.frame_input(Vec2::ZERO, |n| down.contains(&n))
}

/// Every default key does what it did when the keys were written in the client's code.
#[test]
fn default_table_equals_the_old_keys() {
    let none = FrameInput::default();
    let slot = |weapon_slot| FrameInput {
        weapon_slot,
        ..none
    };
    #[rustfmt::skip]
    let old = [
        ("KeyW", FrameInput { forward: true, ..none }),
        ("KeyS", FrameInput { back: true, ..none }),
        ("KeyA", FrameInput { left: true, ..none }),
        ("KeyD", FrameInput { right: true, ..none }),
        ("Space", FrameInput { jump: true, ..none }),
        ("ControlLeft", FrameInput { crouch: true, ..none }),
        ("KeyC", FrameInput { crouch: true, ..none }),
        ("MouseLeft", FrameInput { fire: true, ..none }),
        ("MouseRight", FrameInput { alt_fire: true, ..none }),
        ("KeyR", FrameInput { reload: true, ..none }),
        ("Digit1", slot(1)),
        ("Digit2", slot(2)),
        // New: these slots had no key.
        ("Digit3", slot(3)),
        ("Digit4", slot(4)),
        ("Digit5", slot(5)),
        ("Digit6", slot(6)),
        ("Digit7", slot(7)),
    ];
    let b = Bindings::default();
    for i in INPUTS {
        let want = old
            .iter()
            .find(|(n, _)| *n == i.name)
            .map_or(none, |(_, f)| *f);
        assert_eq!(frame(&b, &[i.name]), want, "{}", i.name);
    }
    // Several at once; the lowest weapon slot wins, as before.
    let all = frame(&b, &["KeyW", "KeyD", "MouseLeft", "Digit2", "Digit1"]);
    assert!(all.forward && all.right && all.fire && !all.jump);
    assert_eq!(all.weapon_slot, 1);
    // The mouse movement passes through untouched.
    let f = b.frame_input(Vec2::new(3.5, -2.0), |_| false);
    assert_eq!(f.mouse_delta_px, Vec2::new(3.5, -2.0));
}

#[test]
fn tables_are_consistent() {
    for (i, a) in ACTIONS.iter().enumerate() {
        assert!(ACTIONS[..i].iter().all(|b| b.id != a.id), "{}", a.id);
        for n in a.defaults {
            assert!(input_by_name(n).is_some() && fixed_reason(n).is_none());
        }
        assert!(Bindings::default().conflicts(a.id).is_empty(), "{}", a.id);
    }
    let printable = |s: &str| s.chars().all(|c| (' '..='~').contains(&c));
    for (i, a) in INPUTS.iter().enumerate() {
        let same = |b: &InputDef| b.name == a.name || b.label == a.label;
        assert!(!INPUTS[..i].iter().any(same), "{}", a.name);
        assert!(printable(a.label), "the HUD font is ASCII: {}", a.label);
    }
}

#[test]
fn weapon_slots_reach_the_player_input_and_the_wire() {
    let b = Bindings::default();
    let mut mapper = InputMapper::default();
    for slot in 1..=7u8 {
        mapper.push_frame(&frame(&b, &[&format!("Digit{slot}")]));
        let input = mapper.next_tick(Tick(u32::from(slot)), 1);
        assert_eq!(input.weapon_slot, slot);
        assert_eq!(
            PlayerInput::from_bytes(&input.to_bytes())
                .unwrap()
                .weapon_slot,
            slot
        );
    }
    // A rebound key ends up in the same place.
    let mut b = b;
    b.assign(action::FIRE, "KeyF").unwrap();
    mapper.push_frame(&frame(&b, &["KeyF"]));
    assert_eq!(mapper.next_tick(Tick(9), 1).buttons, Buttons::FIRE);
}

#[test]
fn section_round_trip_stores_only_changes() {
    let mut b = Bindings::default();
    assert_eq!(b.to_section(), json!({}));
    assert_eq!(b.assign(action::RELOAD, "KeyF"), Ok(vec![]));
    assert_eq!(b.assign(action::JUMP, "Mouse4"), Ok(vec![]));
    let section = b.to_section();
    assert_eq!(section, json!({"reload": ["KeyF"], "jump": ["Mouse4"]}));
    assert_eq!(from_section(section), b);
    assert_eq!(b.label(action::JUMP), "Mouse 4");
    assert_eq!(b.label(action::CROUCH), "Left Ctrl, C");
    // Back to the default by hand: nothing left to store.
    b.assign(action::RELOAD, "KeyR").unwrap();
    assert_eq!(b.to_section(), json!({"jump": ["Mouse4"]}));
}

#[test]
fn unknown_names_survive_saving() {
    let mut b = from_section(json!({
        "open_inventory": ["KeyI"],
        "reload": ["PadWest", "KeyF"],
        "a_new_format": {"hold": true},
    }));
    assert_eq!(names_of(&b, action::RELOAD), ["KeyF"]);
    b.assign(action::RELOAD, "KeyG").unwrap();
    b.assign(action::JUMP, "KeyJ").unwrap();
    // Even losing its last known key keeps the unknown one.
    b.assign(action::CROUCH, "KeyG").unwrap();
    let want = json!({
        "open_inventory": ["KeyI"],
        "reload": ["PadWest"],
        "a_new_format": {"hold": true},
        "jump": ["KeyJ"],
        "crouch": ["KeyG"],
    });
    assert_eq!(b.to_section(), want);
    assert!(
        b.inputs_of(action::RELOAD).is_empty(),
        "unbound, not default"
    );
    b.reset_all();
    assert_eq!(
        b.to_section(),
        json!({"open_inventory": ["KeyI"], "a_new_format": {"hold": true}})
    );
}

#[test]
fn broken_sections_mean_defaults() {
    let d = Bindings::default();
    for text in [
        "",
        "{oops",
        "[]",
        "7",
        "{}",
        r#"{"bindings": 5}"#,
        r#"{"bindings": ["KeyW"]}"#,
    ] {
        assert_eq!(Bindings::from_settings_text(text), d, "{text}");
    }
    let b = from_section(json!({
        "jump": "KeyJ",                                   // not a list: default
        "fire": null,
        "reload": [],                                     // unbound on purpose
        "crouch": [1, null, "KeyX", "KeyX", ["KeyY"]],    // junk and duplicates
        "back": ["Escape", "F5", "KeyB"],                 // fixed keys cannot be bound
        "left": vec!["KeyL"; 100_000],
        "right": ["keyd", "KeyÖ", ""],                    // unknown: unbound, not default
    }));
    assert_eq!(names_of(&b, action::JUMP), ["Space"]);
    assert_eq!(names_of(&b, action::FIRE), ["MouseLeft"]);
    assert_eq!(names_of(&b, action::CROUCH), ["KeyX"]);
    assert_eq!(names_of(&b, action::BACK), ["KeyB"]);
    assert_eq!(names_of(&b, action::LEFT), ["KeyL"]);
    assert!(b.to_section()["left"].as_array().unwrap().len() <= MAX_LIST);
    for id in [action::RELOAD, action::RIGHT] {
        assert_eq!(b.label(id), "Not bound");
        assert!(b.is_changed(id));
    }
}

#[test]
fn assigning_a_used_key_moves_it() {
    let mut b = Bindings::default();
    // Reload takes C: crouch keeps Left Ctrl.
    assert_eq!(b.assign(action::RELOAD, "KeyC"), Ok(vec![action::CROUCH]));
    assert_eq!(names_of(&b, action::RELOAD), ["KeyC"]);
    assert_eq!(names_of(&b, action::CROUCH), ["ControlLeft"]);
    // Fire takes Space: jump has no key now, and that is stored as an empty list.
    assert_eq!(b.assign(action::FIRE, "Space"), Ok(vec![action::JUMP]));
    assert!(b.inputs_of(action::JUMP).is_empty());
    assert_eq!(b.to_section()["jump"], json!([]));
    let f = frame(&b, &["Space"]);
    assert!(f.fire && !f.jump);
    assert!(ACTIONS.iter().all(|a| b.conflicts(a.id).is_empty()));
    // The same key again changes nothing.
    let before = b.clone();
    assert_eq!(b.assign(action::FIRE, "Space"), Ok(vec![]));
    assert_eq!(b, before);
}

#[test]
fn conflicts_in_a_hand_written_file_are_found_and_resolved() {
    let mut b = from_section(json!({"reload": ["KeyW"], "weapon_1": ["KeyW", "Digit1"]}));
    let ids = |b: &Bindings, id: &str| b.conflicts(id).iter().map(|a| a.id).collect::<Vec<_>>();
    assert_eq!(
        ids(&b, action::FORWARD),
        [action::RELOAD, action::WEAPONS[0]]
    );
    assert!(ids(&b, action::JUMP).is_empty());
    let f = frame(&b, &["KeyW"]);
    assert!(
        f.forward && f.reload && f.weapon_slot == 1,
        "both work until fixed"
    );
    let losers = b.assign(action::FORWARD, "KeyW").unwrap();
    assert_eq!(losers, [action::RELOAD, action::WEAPONS[0]]);
    assert!(ids(&b, action::FORWARD).is_empty());
    assert_eq!(
        b.to_section(),
        json!({"reload": []}),
        "weapon 1 is back to its default"
    );
}

#[test]
fn reset_one_and_all() {
    let mut b = Bindings::default();
    b.assign(action::JUMP, "KeyR").unwrap(); // reload loses R
    b.assign(action::FIRE, "KeyF").unwrap();
    // Reload gets R back, so jump loses it: no hidden conflict.
    assert_eq!(b.reset(action::RELOAD), [action::JUMP]);
    assert_eq!(names_of(&b, action::RELOAD), ["KeyR"]);
    assert!(!b.is_changed(action::RELOAD) && b.inputs_of(action::JUMP).is_empty());
    assert!(b.reset(action::JUMP).is_empty());
    assert_eq!(names_of(&b, action::FIRE), ["KeyF"], "others stay");
    assert!(b.reset("no_such_action").is_empty());
    b.reset_all();
    assert_eq!(b, Bindings::default());
}

#[test]
fn fixed_and_unknown_names_are_refused() {
    let mut b = Bindings::default();
    let mut fixed: Vec<String> = (1..=12).map(|n| format!("F{n}")).collect();
    fixed.extend(["Escape", "Tab", "Enter", "NumpadEnter", "ArrowUp"].map(String::from));
    for name in &fixed {
        let e = b.assign(action::JUMP, name).unwrap_err();
        assert!(
            matches!(e, BindError::Fixed(i, _) if i.name == name),
            "{name}"
        );
    }
    assert_eq!(
        b.assign(action::JUMP, "Tab").unwrap_err().to_string(),
        "Tab shows the scoreboard"
    );
    assert_eq!(b.assign(action::JUMP, "KeyÖ"), Err(BindError::UnknownInput));
    assert_eq!(b.assign("fly", "KeyF"), Err(BindError::UnknownAction));
    assert_eq!(b, Bindings::default());
    // The menu also uses these, but they are game keys first.
    for name in ["KeyW", "KeyA", "KeyS", "KeyD", "Space"] {
        assert_eq!(fixed_reason(name), None);
    }
}

#[test]
fn a_game_can_add_actions() {
    let mut actions = ACTIONS.to_vec();
    actions.push(def("open_inventory", "Inventory", "Game", &["KeyI"]));
    let section = json!({"open_inventory": ["KeyB"]});
    let b = Bindings::new(actions, section.as_object().unwrap().clone());
    assert!(b.is_down("open_inventory", |n| n == "KeyB"));
    assert!(!b.is_down("open_inventory", |n| n == "KeyI"));
}

#[test]
fn escape_wins_a_capture() {
    assert_eq!(pressed_input(|_| false), None);
    let two = |n: &str| n == "KeyA" || n == "Escape";
    assert_eq!(pressed_input(two).unwrap().name, "Escape");
    assert_eq!(pressed_input(|n| n == "Mouse5").unwrap().label, "Mouse 5");
}

/// The rule of docs/design/game-ui.md 7.2, for keys and mouse buttons, on any binding.
#[test]
fn held_inputs_wait_for_their_release() {
    let mut b = Bindings::default();
    b.assign(action::FIRE, "KeyE").unwrap();
    let mut held = HeldInputs::default();
    let play = |held: &HeldInputs, down: &[&str]| {
        b.frame_input(Vec2::ZERO, |n| down.contains(&n) && !held.is_ignored(n))
    };
    // The menu closes while Space, W, the left button and E are down.
    let down = ["Space", "KeyW", "MouseLeft", "KeyE"];
    held.ignore_held(|n| down.contains(&n));
    assert_eq!(play(&held, &down), FrameInput::default());
    // Still held in later frames: still ignored. A new key works at once.
    held.update(|n| down.contains(&n), |_| false);
    assert_eq!(play(&held, &down), FrameInput::default());
    assert!(play(&held, &["Space", "KeyD"]).right);
    // Space released, E released and pressed again within one frame: both count again.
    let down = ["KeyW", "KeyE"];
    held.update(|n| down.contains(&n), |n| n == "KeyE");
    let f = play(&held, &["Space", "KeyW", "KeyE"]);
    assert!(f.jump && f.fire && !f.forward);
    // Each frame with the menu open starts over: only what is held at the end counts.
    held.ignore_held(|n| n == "KeyA");
    assert!(held.is_ignored("KeyA") && !held.is_ignored("KeyW"));
    held.ignore("MouseLeft");
    assert!(held.is_ignored("MouseLeft") && held.is_ignored("KeyA"));
}
