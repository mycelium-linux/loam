fn main() {
    if let Err(error) = loam_eda_sidecar::serve(loam_eda_sidecar::Backend::Kelvin) {
        eprintln!("loam-kelvin-sidecar: {error}");
        std::process::exit(1);
    }
}
