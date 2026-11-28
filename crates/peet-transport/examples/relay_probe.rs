//! Checks that an iroh endpoint set up the way PeetConnect sets it up reaches a relay.
//!
//! ```text
//! cargo run -p peet-transport --example relay_probe -- <relay-url> [key-file]
//! ```
//!
//! The key file is a PeetConnect key file (`client.key`, `host.key`) or 64 bare hex digits (as
//! the M9 spike wrote them). Without one a temporary key is used, which a relay with an
//! allow-list will refuse. Prints the endpoint ID, the local sockets and how long the endpoint
//! took to come online.

use std::time::{Duration, Instant};

use peet_transport::{BrokerEndpoint, BrokerOptions, DeviceKey};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let relay = args
        .next()
        .ok_or("usage: relay_probe <relay-url> [key-file]")?;
    let key = match args.next() {
        Some(path) => {
            if let Ok(key) = DeviceKey::load(path.as_ref()) {
                key
            } else {
                let text = std::fs::read_to_string(&path)?;
                let hex = text.trim();
                if hex.len() != 64 {
                    return Err("the key file must be a PeetConnect key or 64 hex digits".into());
                }
                let mut seed = [0u8; 32];
                for (i, byte) in seed.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
                }
                DeviceKey::from_seed(seed)
            }
        }
        None => DeviceKey::generate()?,
    };
    let opts = BrokerOptions {
        relay: Some(relay.parse()?),
        port: 0,
        relay_only: false,
    };
    let started = Instant::now();
    let endpoint = BrokerEndpoint::bind(&key, &opts, false).await?;
    println!("id      {}", endpoint.id());
    println!("sockets {:?}", endpoint.local_addrs());
    match tokio::time::timeout(Duration::from_secs(10), endpoint.online()).await {
        Ok(()) => println!("online after {:?}", started.elapsed()),
        Err(_) => println!("not online after 10 s"),
    }
    let closing = Instant::now();
    endpoint.close().await;
    println!("closed in {:?}", closing.elapsed());
    Ok(())
}
