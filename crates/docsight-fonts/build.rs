use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::PathBuf;

const BUNDLED_FILES: &[&str] = &[
    "DejaVuSans.ttf",
    "DejaVuSans-Bold.ttf",
    "DejaVuSans-Oblique.ttf",
    "DejaVuSans-BoldOblique.ttf",
    "LiberationSans-Regular.ttf",
    "LiberationSans-Bold.ttf",
    "LiberationSans-Italic.ttf",
    "LiberationSans-BoldItalic.ttf",
    "LiberationSerif-Regular.ttf",
    "LiberationSerif-Bold.ttf",
    "LiberationSerif-Italic.ttf",
    "LiberationSerif-BoldItalic.ttf",
    "LiberationMono-Regular.ttf",
    "LiberationMono-Bold.ttf",
    "LiberationMono-Italic.ttf",
    "LiberationMono-BoldItalic.ttf",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR missing")?);
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let assets_dir = manifest_dir.join("assets");

    let mut digests = Vec::with_capacity(BUNDLED_FILES.len());
    for file_name in BUNDLED_FILES {
        let path = assets_dir.join(file_name);
        println!("cargo:rerun-if-changed=assets/{file_name}");
        let bytes = std::fs::read(&path)?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        digests.push(digest);
    }

    let mut generated = String::new();
    writeln!(
        generated,
        "const BUNDLED_SHA256: [[u8; 32]; {}] = [",
        BUNDLED_FILES.len()
    )?;
    for digest in &digests {
        write!(generated, "    [")?;
        for (index, byte) in digest.iter().enumerate() {
            if index > 0 {
                write!(generated, ", ")?;
            }
            write!(generated, "0x{byte:02x}")?;
        }
        writeln!(generated, "],")?;
    }
    writeln!(generated, "];")?;
    writeln!(
        generated,
        "const BUNDLED_SHA256_HEX: [&str; {}] = [",
        BUNDLED_FILES.len()
    )?;
    for digest in &digests {
        write!(generated, "    \"")?;
        for byte in digest {
            write!(generated, "{byte:02x}")?;
        }
        writeln!(generated, "\",")?;
    }
    writeln!(generated, "];")?;
    std::fs::write(out_dir.join("bundled_digests.rs"), generated)?;
    Ok(())
}
