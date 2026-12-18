fn main() {
    if let Err(error) = loam_eda_sidecar::serve(loam_eda_sidecar::Backend::Dsp) {
        eprintln!("loam-dsp-sidecar: {error}");
        std::process::exit(1);
    }
}
