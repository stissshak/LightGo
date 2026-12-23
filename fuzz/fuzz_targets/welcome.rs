//! Server -> client, once per connection: the welcome (the rules the client predicts
//! with).
//!
//! `data[0]` picks the entry point:
//! - even: the rest is a sequence of reliable messages (frames, see
//!   `lg_net_fuzz_support::frames`) fed to `WelcomeAssembler::push`, like the client does;
//! - odd: the rest is a welcome *body* for `Welcome::decode_body`. Needed because the
//!   assembler checks a hash over the body first, which random mutations almost never
//!   get right, so without this the body decoder would barely be reached.
//!
//! A decoded welcome must round-trip, and the client must be able to *use* it: a few
//! ticks of movement with the server's `MoveConfig` must not panic or hang.
#![no_main]

use lg_core::Tick;
use lg_engine::demo::scripted_input;
use lg_engine::{MoveState, step};
use lg_math::Vec3;
use lg_net::replication::{Welcome, WelcomeAssembler};
use lg_net_fuzz_support::{DT, frames, world};
use libfuzzer_sys::fuzz_target;

fn check(w: &Welcome) {
    let again = Welcome::decode_body(&w.encode_body()).expect("re-encoded welcome decodes");
    assert_eq!(&again, w);
    let world = world();
    let mut s = MoveState::new(Vec3::new(0.0, 0.0, 0.0), &w.movement);
    for t in 0..8 {
        s = step(&s, &scripted_input(Tick(60 + t)), &w.movement, &world, DT);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    if mode % 2 == 1 {
        if let Ok(w) = Welcome::decode_body(rest) {
            check(&w);
        }
        return;
    }
    let mut asm = WelcomeAssembler::default();
    for (n, msg) in frames(rest).enumerate() {
        if n >= 32 {
            break;
        }
        if let Ok(Some((w, hash))) = asm.push(msg) {
            assert_eq!(hash, w.content_hash());
            check(&w);
        }
    }
});
