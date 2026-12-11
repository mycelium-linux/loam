use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let out = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: projection_fixture DIR"),
    );
    std::fs::create_dir_all(out.join("signatures"))?;
    let wat = include_str!("../fixtures/projection/module.wat");
    std::fs::write(out.join("module.wasm"), wat::parse_str(wat)?)?;
    std::fs::write(
        out.join("spore.toml"),
        r#"schema = 1

[spore]
id = "test.projection"
name = "projection"
version = "0.1.0"
license = "MIT"
summary = "native WIT projection fixture"

[engine]
soil = ">=0.1"
target = "wasm32-wasip2"

[module]
path = "module.wasm"

[launch]
default = "native"
surfaces = ["native"]

[grants]
"loam:image" = "use the host-owned live handler"
"#,
    )?;
    let manifest = soil::spore::load_source(&out)?;
    let lock = soil::spore::compute_lock(&out, &manifest)?;
    std::fs::write(out.join("spore.lock"), lock.render())?;
    std::fs::write(out.join("signatures/local.asc"), b"local test seal\n")?;
    println!("{}", out.display());
    Ok(())
}
