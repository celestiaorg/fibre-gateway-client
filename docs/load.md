# Fibre gateway load

Run from `clients/rust`. Store the plain bearer token in a file with mode `0600`.

```sh
cargo build --release --locked --features http --example fibre-load
./target/release/examples/fibre-load \
  --endpoint https://GATEWAY-HOST:8443 \
  --token-file /path/to/gateway-token \
  --rate 1 --bytes 1048571 --concurrency 4 --duration 1800
```

## Modes

Each cycle generates a new blob. It counts as successful only after all its checks pass.

- **Write-only (default, `--mode put`):** upload the blob and verify its commitment.
- **E2E (`--mode e2e --rpc http://RPC-HOST:26657`):** upload and verify the commitment,
  check the transaction's matching PayForFibre event, then download and compare the bytes.

Configure the gateway and RPC for the intended network; the command does not validate
receipt chain IDs. E2E makes one CometBFT `/tx` query with a 30-second deadline;
missing transactions fail the check. It tests immediate read-back, not retention.

## Controls

The command above shows the defaults. Only `--endpoint` and `--token-file` are required in write-only mode.

- `--rate`: cycles requested per second across the fleet.
- `--bytes`: payload size, from 131,067 to 134,217,723 bytes.
- `--concurrency`: maximum cycles in flight, including all checks.
- `--duration`: seconds to admit new cycles; `0` runs until stopped.

Run separate instances to set independent write-only and E2E rates.

## Results and failures

Stdout is JSONL: start, cycle results, progress every 10 seconds, and a final summary.
Counters include attempts, verified cycles/bytes, errors and skipped cycles. Unknown
outcomes are included in errors. Verified bytes count each successful payload once;
throughput includes drain time, and latency covers successful complete cycles.

- Busy workers and transient failures delay or skip new cycles. Failed uploads are never replayed.
- Permanent HTTP rejections or failed verification stop the run. RPC 408/429 remain transient. Errors identify the failing stage.
- Exit codes: `0` for normal completion (individual requests can still fail), `1` for a fatal error or drain timeout, `2` for invalid configuration.
- Duration expiry or SIGINT/SIGTERM stops new cycles and allows 170 seconds to drain (`330` in E2E mode).
  A signal during drain aborts unfinished cycles and exits `1`.
  Unfinished cycles count as unknown outcomes; their writes may already have succeeded.

## Metrics

Set `OTEL_EXPORTER_OTLP_ENDPOINT=http://COLLECTOR:4318` and
`OTEL_SERVICE_NAME=fibre-load` to enable OTLP/HTTP export. Set
`OTEL_METRIC_EXPORT_INTERVAL=10000` for 10-second exports; the default is 60 seconds.
Standard `OTEL_EXPORTER_OTLP_METRICS_*` settings override the common exporter settings.
Use `http/protobuf` (default) or `http/json`. `OTEL_METRICS_EXPORTER=none` disables export.

| Metric | Type | Measures |
|---|---|---|
| `fibre_load_operations` | Counter | Completed cycles |
| `fibre_load_verified_bytes` | Counter, bytes | Successful payload bytes, counted once |
| `fibre_load_operation_duration` | Histogram, seconds | Whole-cycle latency, including failed or interrupted cycles |

Attributes are `operation=put|e2e` and `outcome=success|error|unknown`.
Unknown outcomes count once. Skipped cycles do not count as operations.
Export failures do not stop traffic; shutdown flushes pending metrics.
JSONL output stays enabled.
