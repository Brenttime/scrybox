// Debug tool: dump vips-twin decode raw bytes. usage:
//   cargo run --release --example dumpdec -- <img> <out.raw>
use std::error::Error;
use std::io::Write;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        return Err("usage: dumpdec <img> <out.raw>".into());
    }
    let bytes = std::fs::read(&args[1])?;
    let img = scrybox_server::cvscan::decode_rgb(&bytes).map_err(|e| format!("decode_rgb: {e}"))?;
    let mut file = std::fs::File::create(&args[2])?;
    file.write_all(&img.px)?;
    // Raw stderr diagnostic (no tracing formatter): parity tooling reads
    // this line verbatim, mirroring the pre-refactor tool and scanmatch.
    writeln!(std::io::stderr(), "{}x{}", img.w, img.h)?;
    Ok(())
}
