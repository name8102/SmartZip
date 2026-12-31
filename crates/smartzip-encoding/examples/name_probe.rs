//! Batch probe for model/compare.py. Keep encoding and truth outside of the detector.
use smartzip_encoding::{decode_name, detect};
use std::{hint::black_box, io, time::Instant};
fn main() {
    let input: Vec<Vec<u8>> = io::stdin()
        .lines()
        .map(|line| {
            line.unwrap()
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
                .collect()
        })
        .collect();
    for raw in &input {
        let d = detect(raw);
        let name = decode_name(raw, d.encoding).unwrap_or_default();
        println!("{} {}", d.confidence, name.escape_unicode());
    }
    let mut times = [0; 5];
    for n in &mut times {
        let start = Instant::now();
        for raw in &input {
            black_box(detect(black_box(raw)));
        }
        *n = start.elapsed().as_nanos() / input.len() as u128;
    }
    times.sort();
    eprintln!("median {} ns/field", times[2]);
}
