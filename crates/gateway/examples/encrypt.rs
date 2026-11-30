//! Helper for manually testing the encrypted score submission path.
//!
//! Usage:
//!   cargo run --example encrypt -- "md5:name:checksum:..." [osuver]
//!
//! Prints the base64 payload and the base64 IV on separate lines.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use simple_rijndael::impls::RijndaelCbc;
use simple_rijndael::paddings::Pkcs7Padding;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(payload) = args.next() else {
        eprintln!("usage: encrypt <payload> [osuver]");
        std::process::exit(1);
    };
    let osuver = args.next().unwrap_or_else(|| "20240101".to_string());

    let key = format!("osu!-scoreburgr---------{osuver}");
    let iv: Vec<u8> = (0..32).map(|i| i as u8 + 1).collect();

    let cipher = RijndaelCbc::<Pkcs7Padding>::new(key.as_bytes(), 32).expect("cipher");
    let encrypted = cipher.encrypt(&iv, payload.into_bytes()).expect("encrypt");

    println!("{}", STANDARD.encode(encrypted));
    println!("{}", STANDARD.encode(iv));
}
