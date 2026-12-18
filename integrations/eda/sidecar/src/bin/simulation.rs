fn main() {
    if let Err(error) = loam_eda_sidecar::serve(loam_eda_sidecar::Backend::Simulation) {
        eprintln!("loam-simulation-sidecar: {error}");
        std::process::exit(1);
    }
}
