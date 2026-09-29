//! Diagnostic: run the installed LaMa graph on a REAL photograph and dump the
//! raw output so the input contract can be verified visually.
//!
//! Run:
//!   cargo run -p yx-inpaint --features lama --example lama_real -- <in.raw> <out.raw>
//!
//! `<in.raw>` must be 512x512 RGB24 (786432 bytes). The output is written in
//! the same layout so ffmpeg can render it.

use std::path::PathBuf;

use yx_inpaint::{engine_for, EngineId, RoiRequest};

const N: usize = 512;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: lama_real <in.raw> <out.raw>");
        std::process::exit(1);
    }
    let input = PathBuf::from(&args[1]);
    let output = PathBuf::from(&args[2]);

    let rgb = std::fs::read(&input).expect("read input");
    if rgb.len() != N * N * 3 {
        eprintln!("input must be exactly {} bytes, got {}", N * N * 3, rgb.len());
        std::process::exit(1);
    }

    // Mask a block in the lower-right (where the real artifact appeared).
    let mut mask = vec![0u8; N * N];
    let (bx, by, bw, bh) = (380usize, 400usize, 110usize, 90usize);
    for y in by..(by + bh).min(N) {
        for x in bx..(bx + bw).min(N) {
            mask[y * N + x] = 255;
        }
    }

    let engine = engine_for(EngineId::Lama);
    let req = RoiRequest {
        rgb: &rgb,
        mask: &mask,
        width: N as u32,
        height: N as u32,
    };
    let out = match engine.inpaint_roi(req) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("inference failed: {e:?}");
            std::process::exit(2);
        }
    };

    // Report what the model produced inside the hole.
    let mut white = 0usize;
    let mut dark = 0usize;
    let mut sum = (0u64, 0u64, 0u64);
    let mut count = 0usize;
    for y in by..(by + bh).min(N) {
        for x in bx..(bx + bw).min(N) {
            let i = (y * N + x) * 3;
            let (r, g, b) = (out.rgb[i], out.rgb[i + 1], out.rgb[i + 2]);
            if r > 250 && g > 250 && b > 250 {
                white += 1;
            }
            if r < 12 && g < 12 && b < 12 {
                dark += 1;
            }
            sum.0 += r as u64;
            sum.1 += g as u64;
            sum.2 += b as u64;
            count += 1;
        }
    }
    println!("hole pixels      : {count}");
    println!("pure white       : {white} ({:.1}%)", 100.0 * white as f32 / count as f32);
    println!("near black       : {dark} ({:.1}%)", 100.0 * dark as f32 / count as f32);
    println!(
        "hole mean rgb    : ({}, {}, {})",
        sum.0 / count as u64,
        sum.1 / count as u64,
        sum.2 / count as u64
    );

    // Also report the input's mean inside the hole for comparison.
    let mut isum = (0u64, 0u64, 0u64);
    for y in by..(by + bh).min(N) {
        for x in bx..(bx + bw).min(N) {
            let i = (y * N + x) * 3;
            isum.0 += rgb[i] as u64;
            isum.1 += rgb[i + 1] as u64;
            isum.2 += rgb[i + 2] as u64;
        }
    }
    println!(
        "input mean rgb   : ({}, {}, {})",
        isum.0 / count as u64,
        isum.1 / count as u64,
        isum.2 / count as u64
    );

    std::fs::write(&output, &out.rgb).expect("write output");
    println!("wrote {output:?} ({} bytes)", out.rgb.len());
}
