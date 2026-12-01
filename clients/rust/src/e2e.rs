//! Upload, chain inclusion and read-back checks. Requires the `e2e` feature.

use std::time::Duration;

use crate::{parse_blob_id, Client, HttpError, Receipt};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use sha2::{Digest, Sha256};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The stage that failed during an E2E check.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("put failed: {0}")]
    Put(HttpError),
    #[error("chain request failed: {0}")]
    ChainRequest(#[from] reqwest::Error),
    #[error("chain check failed: {0}")]
    ChainCheck(BoxError),
    #[error("get failed: {0}")]
    Get(HttpError),
    #[error("read-back does not match")]
    ReadMismatch,
}

/// Uploads and verifies the commitment, checks its PayForFibre event, then compares the downloaded bytes.
///
/// The gateway and CometBFT RPC must use the intended network. Receipt chain IDs are not validated.
/// The chain query has a 30-second timeout. A failure does not retry the upload.
pub async fn put_verify_get(
    client: &Client,
    rpc: &reqwest::Client,
    rpc_endpoint: &str,
    data: Bytes,
) -> Result<Receipt, Error> {
    let size = data.len();
    let digest = Sha256::digest(&data);
    let receipt = client.put(data).await.map_err(Error::Put)?;

    let url = format!("{}/tx", rpc_endpoint.trim_end_matches('/'));
    let tx: serde_json::Value = rpc
        .get(url)
        .query(&[("hash", format!("0x{}", receipt.tx_hash))])
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let blob_id =
        parse_blob_id(&receipt.blob_id).map_err(|error| Error::ChainCheck(error.into()))?;
    check_pay_for_fibre(&tx, &blob_id[1..]).map_err(Error::ChainCheck)?;

    let back = client.get(&receipt.blob_id).await.map_err(Error::Get)?;
    if back.len() != size || Sha256::digest(&back) != digest {
        return Err(Error::ReadMismatch);
    }
    Ok(receipt)
}

/// Checks that a CometBFT `/tx` response succeeded and holds an
/// `EventPayForFibre` for `commitment`.
fn check_pay_for_fibre(tx: &serde_json::Value, commitment: &[u8]) -> Result<(), BoxError> {
    let result = &tx["result"]["tx_result"];
    // CometBFT omits `code` when it is 0.
    if result["code"].as_u64().unwrap_or(0) != 0 {
        return Err(format!("tx failed: {tx}").into());
    }
    let events = result["events"].as_array().ok_or("no events")?;
    for event in events {
        if event["type"] != "celestia.fibre.v1.EventPayForFibre" {
            continue;
        }
        for attr in event["attributes"].as_array().ok_or("no attributes")? {
            if attr["key"] != "commitment" {
                continue;
            }
            // The value is a JSON string holding base64.
            let value: String = serde_json::from_str(attr["value"].as_str().ok_or("bad value")?)?;
            if STANDARD.decode(value)? == commitment {
                return Ok(());
            }
        }
    }
    Err("no EventPayForFibre for this commitment".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checks_each_stage_before_reporting_success() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::thread;
        use std::time::Instant;

        let vectors: serde_json::Value =
            serde_json::from_slice(include_bytes!("../../testdata/commitment_vectors.json"))
                .unwrap();
        let vector = &vectors["vectors"][1];
        let data: Bytes = (0..vector["size"].as_u64().unwrap() as u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect::<Vec<_>>()
            .into();
        let receipt = serde_json::json!({
            "chain_id": "test-chain",
            "tx_hash": "ab".repeat(32),
            "blob_id": vector["blob_id"],
            "promise_height": 9,
            "commitment_proof": {"row_root_siblings": vector["row_root_siblings"]},
        });
        let blob_id = parse_blob_id(vector["blob_id"].as_str().unwrap()).unwrap();
        let tx = serde_json::json!({"result": {"tx_result": {"events": [{
            "type": "celestia.fibre.v1.EventPayForFibre",
            "attributes": [{"key": "commitment", "value": serde_json::to_string(&STANDARD.encode(&blob_id[1..])).unwrap()}],
        }]}}});

        for case in [
            "ok",
            "put",
            "chain_request",
            "chain_check",
            "get",
            "mismatch",
        ] {
            let mut replies = vec![("200 OK", receipt.to_string().into_bytes())];
            if case == "put" {
                replies[0] = ("502 Bad Gateway", b"{}".to_vec());
            } else {
                replies.push(match case {
                    "chain_request" => ("503 Service Unavailable", b"{}".to_vec()),
                    "chain_check" => (
                        "200 OK",
                        b"{\"result\":{\"tx_result\":{\"code\":1}}}".to_vec(),
                    ),
                    _ => ("200 OK", tx.to_string().into_bytes()),
                });
                if !case.starts_with("chain_") {
                    let mut back = data.to_vec();
                    if case == "mismatch" {
                        back[0] ^= 1;
                    }
                    replies.push(if case == "get" {
                        ("500 Internal Server Error", b"{}".to_vec())
                    } else {
                        ("200 OK", back)
                    });
                }
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let expected_data = data.clone();
            let expected_blob = vector["blob_id"].clone();
            let server = thread::spawn(move || {
                for (index, (status, body)) in replies.into_iter().enumerate() {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock
                                    && Instant::now() < deadline =>
                            {
                                thread::sleep(Duration::from_millis(1))
                            }
                            Err(error) => panic!("missing request {index}: {error}"),
                        }
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let target = line.split_whitespace().nth(1).unwrap().to_owned();
                    let mut length = 0;
                    let mut authorised = false;
                    loop {
                        line.clear();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        let (name, value) = line.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        if name.eq_ignore_ascii_case("authorization") {
                            assert_eq!(value.trim(), "Bearer token");
                            authorised = true;
                        }
                    }
                    let mut sent = vec![0; length];
                    reader.read_exact(&mut sent).unwrap();
                    assert_eq!(
                        authorised,
                        index != 1,
                        "RPC must not receive the gateway token"
                    );
                    match index {
                        0 => {
                            assert_eq!(target, "/v1/put");
                            assert_eq!(sent, expected_data);
                        }
                        1 => assert_eq!(target, format!("/tx?hash=0x{}", "ab".repeat(32))),
                        2 => {
                            assert_eq!(target, "/v1/get");
                            let sent: serde_json::Value = serde_json::from_slice(&sent).unwrap();
                            assert_eq!(sent["blob_id"], expected_blob);
                        }
                        _ => unreachable!(),
                    }
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .unwrap();
                    stream.write_all(&body).unwrap();
                }
            });
            let result = put_verify_get(
                &Client::new(&url, "token"),
                &reqwest::Client::new(),
                &url,
                data.clone(),
            )
            .await;
            server.join().unwrap();
            match case {
                "ok" => assert_eq!(result.unwrap().blob_id, vector["blob_id"]),
                "put" => assert!(matches!(result, Err(Error::Put(_)))),
                "chain_request" => assert!(matches!(result, Err(Error::ChainRequest(_)))),
                "chain_check" => assert!(matches!(result, Err(Error::ChainCheck(_)))),
                "get" => assert!(matches!(result, Err(Error::Get(_)))),
                "mismatch" => assert!(matches!(result, Err(Error::ReadMismatch))),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn finds_the_commitment() {
        let commitment = [7u8; 32];
        let value = serde_json::to_string(&STANDARD.encode(commitment)).unwrap();
        let tx = |code: u64, value: &str| {
            let mut tx = serde_json::json!({"result": {"tx_result": {"events": [
                {"type": "message", "attributes": [{"key": "action", "value": "/celestia.fibre.v1.MsgPayForFibre"}]},
                {"type": "celestia.fibre.v1.EventPayForFibre", "attributes": [
                    {"key": "commitment", "value": value, "index": true},
                    {"key": "signer", "value": "\"celestia1...\"", "index": true},
                ]},
            ]}}});
            if code != 0 {
                tx["result"]["tx_result"]["code"] = code.into();
            }
            tx
        };
        check_pay_for_fibre(&tx(0, &value), &commitment).unwrap();
        assert!(check_pay_for_fibre(&tx(0, &value), &[8u8; 32]).is_err());
        assert!(check_pay_for_fibre(&tx(1, &value), &commitment).is_err());
        let rpc_error = serde_json::json!({"error": {"code": -32603, "message": "tx not found"}});
        assert!(check_pay_for_fibre(&rpc_error, &commitment).is_err());
    }
}
