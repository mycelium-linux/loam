//! `metrics-qual`: a real Soil HTTP app that exercises counter, gauge and
//! histogram writes through `soil:metrics@0.2.0`.

wit_bindgen::generate!({
    path: "wit",
    world: "metrics-qual",
    generate_all,
});

use soil::metrics::metrics::{self, Kind, Sample};
use wasi::http::types::{
    Fields, IncomingRequest, OutgoingBody, OutgoingResponse, ResponseOutparam,
};

struct Component;

export!(Component);

impl exports::wasi::http::incoming_handler::Guest for Component {
    fn handle(_request: IncomingRequest, response_out: ResponseOutparam) {
        // A metric never fails the work it describes: a refused write leaves
        // the response intact, and a scrape shows why the series is absent.
        let _ = metrics::emit(&[
            Sample {
                name: "metrics_qual_requests_total".to_owned(),
                kind: Kind::Counter,
                value: 1.0,
                help: Some("Requests metrics-qual answered".to_owned()),
                unit: Some("requests".to_owned()),
                labels: vec![("route".to_owned(), "root".to_owned())],
                buckets: Vec::new(),
            },
            Sample {
                name: "metrics_qual_inflight_requests".to_owned(),
                kind: Kind::Gauge,
                value: 1.0,
                help: Some("Requests currently being answered".to_owned()),
                unit: Some("requests".to_owned()),
                labels: Vec::new(),
                buckets: Vec::new(),
            },
            Sample {
                name: "metrics_qual_request_seconds".to_owned(),
                kind: Kind::Histogram,
                value: 0.05,
                help: Some("Synthetic request duration".to_owned()),
                unit: Some("seconds".to_owned()),
                labels: Vec::new(),
                buckets: vec![0.01, 0.1, 1.0],
            },
        ]);

        let response = OutgoingResponse::new(Fields::new());
        if response.set_status_code(200).is_err() {
            return;
        }
        let Ok(body) = response.body() else {
            return;
        };
        ResponseOutparam::set(response_out, Ok(response));
        let Ok(stream) = body.write() else {
            return;
        };
        let _ = stream.blocking_write_and_flush(b"ok\n");
        drop(stream);
        let _ = OutgoingBody::finish(body, None);
    }
}
