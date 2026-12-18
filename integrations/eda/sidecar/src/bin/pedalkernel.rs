fn main() {
    if let Err(error) = loam_eda_sidecar::serve(loam_eda_sidecar::Backend::PedalKernel) {
        eprintln!("loam-pedalkernel-sidecar: {error}");
        std::process::exit(1);
    }
}
