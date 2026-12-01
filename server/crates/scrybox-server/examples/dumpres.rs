// Debug tool: dump vips-twin resize raw bytes for parity vs the container's
// sharp raw output. usage: dumpres <img> <outW> <outH> <out.raw> [width-only]
use std::error::Error;
use std::io::Write;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        return Err("usage: dumpres <img> <outW> <outH> <out.raw> [width-only]".into());
    }
    let bytes = std::fs::read(&args[1])?;
    let ow: usize = args[2].parse()?;
    let oh: usize = args[3].parse()?;
    let img = scrybox_server::cvscan::decode_rgb(&bytes).map_err(|e| format!("decode_rgb: {e}"))?;
    let r = scrybox_server::cvscan::resize_fill(&img, ow, oh);
    let mut file = std::fs::File::create(&args[4])?;
    file.write_all(&r.px)?;
    // Raw stderr diagnostic (no tracing formatter): parity tooling reads
    // this line verbatim, mirroring the pre-refactor tool and scanmatch.
    writeln!(
        std::io::stderr(),
        "{}x{} -> {}x{} ({} B)",
        img.w,
        img.h,
        r.w,
        r.h,
        r.px.len()
    )?;
    Ok(())
}
