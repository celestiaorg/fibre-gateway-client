# Fibre gateway background load

`fibre-load` sends distinct blobs through the Rust gateway client. The client
checks each commitment before the command counts a successful write. Configure
the gateway and, in E2E mode, the RPC for the intended network. The command does
not validate the receipt's chain ID.
The default `put` mode generates write load. The `e2e` mode also checks the chain
transaction and reads the blob back, using the same helper as `put_verify_get`.

## Build and run

From `clients/rust`, build the command at the commit selected for the run:

```sh
cargo build --release --locked --features http --example fibre-load
```

Put the bearer token in a file with mode `0600`. Use one plain token with no name
prefix. Do not pass a token on the command line.

```sh
./target/release/examples/fibre-load \
  --endpoint https://GATEWAY-HOST:8443 \
  --token-file /path/to/gateway-token \
  --rate 1 --bytes 1048571 --concurrency 4 --duration 1800
```

The endpoint and token file are required. The other values above are defaults.
`--rate` is the total requested cycles per second across the fleet, not per worker.
`--concurrency` caps complete cycles in flight, including verification.
`--duration` is the admission window in whole seconds; `0` runs until a signal.
The command accepts rates from 0.001 to 10,000 blobs/s, 1 to 1,024 workers, and
finite windows of up to one year. Payloads must be 131,067 to 134,217,723 bytes.

Confirm the deployed gateway limit and existing traffic before increasing the
concurrency. The command uses the SDK's HTTP/2 pool to send requests to each DNS
address in turn, even at low rates. The SDK refreshes that pool from DNS. Large
uploads can be slower over HTTP/2; this command targets steady background load.

## Write-only load (default)

Without `--mode`, or with `--mode put`, each cycle generates a new blob of
`--bytes` bytes, uploads it, and verifies the returned commitment against the
original bytes. It counts success after commitment verification.
This mode does not query the chain or download the blob. It needs no RPC endpoint.

## End-to-end load

Add `--mode e2e --rpc http://RPC-HOST:26657` to enable chain checks and read-back.
The RPC endpoint must serve CometBFT `/tx` queries for the gateway's network.
Each cycle:

1. Generates a new blob of `--bytes` bytes.
2. Uploads it and verifies the returned commitment.
3. Asks the RPC node whether the transaction succeeded with a matching PayForFibre event.
4. Downloads the blob and checks that its bytes match the original.

It counts success only after all four steps pass. `--rate` controls how many
cycles it tries to start each second; `--concurrency` limits how many run at once.
The standalone `put_verify_get` example instead takes a file path and runs this
flow once with that file's contents.

Run two instances with separate rates for bulk writes and E2E checks. Each
successful E2E cycle adds one write and one read. Reads of newly written blobs
do not establish long-term retention or guarantee cache-independent retrieval.
The RPC check uses one node's view, not a light-client proof.

## Admission and failures

There is no pending request queue. The command skips scheduled writes while all
workers are busy or the gateway asks it to wait. It also skips missed timer slots
instead of sending a catch-up burst. Every admitted write has a different payload.

Transient failures delay new submissions with jittered exponential backoff,
capped at 30 seconds. A longer `Retry-After` takes precedence. No failed upload is
replayed. A server error other than `503`, or a transport failure after connection,
counts as an unknown outcome: the gateway may have stored and paid for the blob.

Invalid credentials, other permanent HTTP rejections, and a
failed commitment check stop admission and return exit code `1`. Invalid command
configuration or an unreadable/invalid token file returns `2`.

In E2E mode, RPC transport failures and transient read failures delay new cycles.
A failed chain check or byte comparison stops admission and returns `1`.
The command makes one RPC query with a 30-second deadline; it does not poll for
transaction indexing. A missing transaction therefore fails the chain check.
Error records identify the failing stage: `put`, `chain_check` or `get`.

At the end of the window, or on SIGINT/SIGTERM, the command stops admission and
allows existing cycles up to 170 seconds in `put` mode or 330 seconds in `e2e`
mode to finish. Unfinished cycles count as unknown outcomes; their writes may
already have succeeded. A drain timeout returns `1`. A normal window or signal
returns `0`, even if individual requests failed; inspect the counters.
For systemd, use `Restart=no` and `TimeoutStopSec=180s` (`340s` for E2E mode).

## Output and measurement

Stdout contains JSON lines: one `start`, one `put` or `e2e` per completed cycle,
`progress` every ten seconds during admission, and one final `summary`.
Successful cycle records include receipts with their returned chain IDs for later
checks. Error records contain a fixed outcome and HTTP status, without server
messages or credentials.

`stats` counters are cumulative for the run:

- `attempted` and `attempted_bytes`: admitted requests and payload bytes.
- `verified` and `verified_bytes`: successful cycles and their payload bytes.
  E2E mode counts success only after all checks pass; bytes count the payload once.
- `errors`: all failed or unfinished attempts. `unknown` is a subset of `errors`.
- `skipped`: scheduled writes that were not admitted.
- `http_statuses`: counts of non-success HTTP responses, by status.

Latency covers the complete cycle, including chain checks and reads in E2E mode.
Mean and maximum latency cover successful cycles only. Counters include completions
during drain. `elapsed_seconds` includes drain; `admission_seconds` excludes it.
`verified_bytes_per_second` divides verified bytes by elapsed time. For interval
goodput, divide the change in verified bytes by the change in elapsed seconds.
Do not compare offered bytes directly with chain throughput as if all puts passed.

Keep the configuration, client commit, host details and UTC start/end times with
each result. Check load-host CPU, memory and network use alongside gateway and
chain metrics. Memory grows with blob size and concurrency, including proof work.

## Checks

```sh
cargo test --all-features --locked
cargo clippy --all-features --all-targets --locked -- -D warnings
```
