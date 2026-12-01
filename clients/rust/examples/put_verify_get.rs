//! Puts a file, verifies its commitment and the on-chain PayForFibre, then reads it back.
//!
//! ```sh
//! GW=https://<gateway-host>:8443 TOKEN=... RPC=<corto-1 CometBFT RPC URL> \
//!   cargo run --release --features e2e --example put_verify_get -- blob.bin
//! ```

use bytes::Bytes;
use fibre_gateway_client::{e2e::put_verify_get, Client};

type Error = Box<dyn std::error::Error>;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: put_verify_get <blob>")?;
    let data = Bytes::from(std::fs::read(path)?);
    let client = Client::new(std::env::var("GW")?, std::env::var("TOKEN")?);
    let receipt = put_verify_get(
        &client,
        &reqwest::Client::new(),
        &std::env::var("RPC")?,
        data,
    )
    .await?;
    println!("ok {} {}", receipt.blob_id, receipt.tx_hash);
    Ok(())
}
