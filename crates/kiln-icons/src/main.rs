//! `cargo run -p kiln-icons`: regenerates the icon assets in `assets/` from `assets/icon.svg`.

use std::path::Path;

use anyhow::Result;

fn main() -> Result<()> {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
    let source = std::fs::read_to_string(assets.join("icon.svg"))?;
    let outputs = kiln_icons::outputs(&source)?;
    kiln_icons::write(&assets, &outputs)?;
    for output in &outputs {
        println!("assets/{}", output.path.display());
    }
    Ok(())
}
