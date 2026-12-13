//! Command that exercises the `soil:live-media` plugin end to end.
wit_bindgen::generate!({
    path: "wit",
    world: "guest",
    generate_all,
});

use soil::live_media::control::{self, Error, StartRequest};

struct Component;

impl exports::wasi::cli::run::Guest for Component {
    fn run() -> Result<(), ()> {
        let request = StartRequest {
            stream_id: "fixture".into(),
            source_id: "synthetic".into(),
            display_name: "Fixture NVENC".into(),
            zone: "fixture".into(),
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 2000,
            ttl_secs: 60,
        };
        let started = control::start(&request).map_err(report)?;
        println!(
            "start {} {} {}",
            started.state, started.session_id, started.epoch
        );
        let attached = control::attach("fixture", started.epoch).map_err(report)?;
        println!("attach {} {}", attached.affinity, attached.media_endpoint);
        let reconnected = control::reconnect("fixture", started.epoch).map_err(report)?;
        println!("reconnect {} {}", reconnected.state, reconnected.epoch);
        match control::attach("fixture", started.epoch) {
            Err(Error::StaleEpoch) => println!("stale-epoch fenced"),
            other => {
                eprintln!("stale epoch was not fenced: {other:?}");
                return Err(());
            }
        }
        let current = control::attach("fixture", reconnected.epoch).map_err(report)?;
        println!("reattach {}", current.affinity);
        let discovery = control::discover("live", Some("fixture".into())).map_err(report)?;
        println!(
            "discover {} {}",
            discovery.candidates.len(),
            discovery.selected.is_some()
        );
        let stopped = control::stop("fixture", reconnected.epoch).map_err(report)?;
        println!("stop {}", stopped.state);
        Ok(())
    }
}

fn report(error: Error) -> () {
    eprintln!("live-media error: {error:?}");
}

export!(Component);
