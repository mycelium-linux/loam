//! Minimal pure Unibus adapter fixture.
//!
//! It observes one namespaced kind, copies each body to another kind, and does
//! nothing when there is no input. The host decides when to call `probe`; the
//! guest has no timer, loop or resident work.

wit_bindgen::generate!({
    path: "wit",
    world: "adapter",
    generate_all,
});

use soil::unibus::bus;

struct Component;

impl Guest for Component {
    fn probe() -> u32 {
        let Ok(page) = bus::poll(&["loam.adapter.in.v1".into()], None, 8) else {
            return 0;
        };
        let mut forwarded = 0;
        for frame in page.frames {
            if bus::publish("loam.adapter.out.v1", &frame.body, None, 0).is_ok() {
                forwarded += 1;
            }
        }
        forwarded
    }
}

export!(Component);
