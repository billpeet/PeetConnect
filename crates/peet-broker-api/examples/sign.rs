//! Prints the signature headers for one broker request, for poking the API with curl.
//!
//! ```text
//! cargo run -p peet-broker-api --example sign -- <seed-file> <METHOD> <path> [body]
//! curl -H "$(...)" ...   # one header per line: name: value
//! ```
//!
//! The seed file holds a device key: a PeetConnect key file (`client.key`, `host.key`, with
//! its comment line) or 64 bare hex digits.

use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [seed_file, method, path, rest @ ..] = args.as_slice() else {
        return Err("usage: sign <seed-file> <METHOD> <path> [body]".into());
    };
    let body = rest.first().map_or("", String::as_str);
    let text = std::fs::read_to_string(seed_file)?;
    let hex = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .ok_or("no key in the seed file")?;
    let seed: [u8; 32] = peet_broker_api::unhex(hex).ok_or("the seed must be 64 hex digits")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    for (name, value) in peet_broker_api::sign_request(&seed, method, path, now, body.as_bytes()) {
        println!("{name}: {value}");
    }
    Ok(())
}
