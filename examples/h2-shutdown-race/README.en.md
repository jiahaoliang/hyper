# HTTP/2 Client Shutdown Race: Hyper 0.14.30 vs 1.8.1

> [中文完整报告](README.md) · [中文通俗版](SUMMARY.md)

## TL;DR

When upgrading from **Hyper 0.14.30 (`h2 0.3.26`)** to **Hyper 1.8.1 (`h2 0.4.13`)**, a small fraction of HTTP/2 client connections can remain open past workload completion instead of shutting down promptly.

- **Root cause in `h2 0.4.13`**: A narrow race window exists between `maybe_close_connection_if_no_streams()` and `has_streams_or_other_references()`, which can cause `h2` to miss its shutdown self-wake. Fixed upstream in [hyperium/h2#956](https://github.com/hyperium/h2/pull/956) (commit [`e43124bb`](https://github.com/hyperium/h2/commit/e43124bb5579bae0306d4a8f70dc127a640534c4)).
- **Why Hyper 0.14.30 and 1.8.1 diverge visibly**: When `drop_rx` first closes, Hyper 0.14.30's `select` branch drops `cancel_tx` and immediately enters `conn.await`, polling the underlying `h2::client::Connection` a second time in the same outer poll. Hyper 1.8.1's `ConnTask::poll` drops `cancel_tx` and returns `Poll::Pending` directly without that second poll.

## Code-Level Summary

1. **`h2 0.4.13` snapshot window** ([`src/client.rs#L1438-L1451`](https://github.com/hyperium/h2/blob/2aeb81fdb5f1d96ee035266186f94fa2927616c7/src/client.rs#L1438-L1451)):
   - `h2` calls `maybe_close_connection_if_no_streams()` *before* taking the `has_streams_or_other_references()` snapshot.
   - If the last `h2` handle is dropped between those two calls (with no saved stream waker available), the snapshot already reads `false`, so the end-of-poll self-wake check short-circuits.
   - Moving the snapshot *before* `maybe_close_connection_if_no_streams()` fixes this window ([`rust/controls/h2-956.patch`](rust/controls/h2-956.patch), upstream [`e43124bb`](https://github.com/hyperium/h2/commit/e43124bb5579bae0306d4a8f70dc127a640534c4)).

2. **`hyper` driver difference on `drop_rx` completion**:
   - **Hyper 0.14.30** ([`src/proto/h2/client.rs#L185-L203`](https://github.com/hyperium/hyper/blob/618a18580ae14776c05ab6789a82b5c43281fe8b/src/proto/h2/client.rs#L185-L203)): `futures_util::future::select(conn, drop_rx)` polls `conn` first; when `drop_rx` completes (`Either::Right`), it drops `cancel_tx` and runs `conn.await`, performing an immediate second poll of `conn` within the same task wakeup.
   - **Hyper 1.8.1** ([`src/proto/h2/client.rs#L337-L354`](https://github.com/hyperium/hyper/blob/166c6cacc74b215674937e782b3ab2cbd8b69883/src/proto/h2/client.rs#L337-L354)): `ConnTask::poll` polls `this.conn` first; if `Pending`, it polls `drop_rx`, drops `cancel_tx`, and returns `Poll::Pending`.
   - Adding a single `this.conn.as_mut().poll(cx)` right after `drop(this.cancel_tx.take()...)` restores the 0.14 behavior on this branch ([`rust/controls/hyper-repoll.patch`](rust/controls/hyper-repoll.patch)).

> **Caveat**: Hyper 0.14.30 is not strictly immune under every interleaving. If `drop_rx` was already consumed on an earlier poll, or if the last handle drops after `h2 0.4.13`'s snapshot, the two stacks behave differently—and `0.14` can wait while `1.8 + 0.4.13` closes via `h2`'s snapshot compensation. See the deterministic state model in [`shutdown_demo.py`](shutdown_demo.py).

## Controlled Rust Benchmark

The harness in [`rust/src/main.rs`](rust/src/main.rs) (pinned via [`rust/Cargo.lock`](rust/Cargo.lock)) runs both client stacks over real loopback TCP on a 4-worker Tokio runtime. For each connection (`get` workload), it sends two GET requests, spawns independent tasks to read both response bodies (`ping`), drops `SendRequest`, awaits the body tasks, and checks whether both endpoints close within a **1-second** deadline.

Across 12 interleaved batches (**60,000 connections per client** per build; see [`rust/results.txt`](rust/results.txt)):

| Build (60,000 connections / client) | `hyper 0.14.30` + `h2 0.3.26` | `hyper 1.8.1` + `h2 0.4.13` |
|---|---:|---:|
| Stock published crates | 0 timeouts | **13 timeouts** |
| `h2-956` (backport `#956` to `h2 0.4.13` only) | 0 timeouts | 0 timeouts |
| `hyper-repoll` (1 extra `poll` in `hyper 1.8.1` only) | 0 timeouts | 0 timeouts |

All 13 timeouts on stock `hyper 1.8.1` + `h2 0.4.13` reported the exact same state at the 1s deadline:
- `tcp_dropped=false` (the client-side `TcpStream` wrapper has not been dropped yet)
- `peer_ended=false` (the local `h2` server accept loop is still waiting)
- `dispatch_ended=true` (Hyper's public `Connection` future has already exited cleanly)

## Reproduction

### 1. Stock crates

Use `--locked` so Cargo keeps `h2 0.4.13` from [`rust/Cargo.lock`](rust/Cargo.lock) instead of resolving a newer `h2` release that already includes `#956`:

```sh
cd examples/h2-shutdown-race/rust
cargo run --release --locked -- 5000 get
# Or run 20,000 connections per client to increase hit probability (~2.17 / 10k observed):
cargo run --release --locked -- 20000 get
```

### 2. Control builds (`h2-956` and `hyper-repoll`)

Requires `bash`, `jq`, and `patch`. [`rust/controls/build.sh`](rust/controls/build.sh) copies the target crate from Cargo's cache into a new directory, applies a single patch, and builds offline with `--locked`:

```sh
cd examples/h2-shutdown-race/rust
work=$(mktemp -d)
bash controls/build.sh h2-956 "$work/h2-956"
bash controls/build.sh hyper-repoll "$work/hyper-repoll"
"$work/h2-956/target/release/hyper-close-comparison" 20000 get
"$work/hyper-repoll/target/release/hyper-close-comparison" 20000 get
```

### 3. Deterministic control-flow model (Python 3, no dependencies)

```sh
cd examples/h2-shutdown-race
python3 shutdown_demo.py
python3 shutdown_demo.py --case gap --trace
python3 shutdown_demo.py --matrix
```

## Resolution & Production Debugging Notes

- **Fix**: Upgrade `h2` to a release containing [`hyperium/h2#956`](https://github.com/hyperium/h2/pull/956).
- **Long-lived `ESTABLISHED` sockets in production**: A single missed self-wake explains why a connection can stall without external activity, but if HTTP/2 keepalive pings are enabled and active on idle connections, the ping timer will wake the connection driver periodically. For sockets staying `ESTABLISHED` for hours, also check whether a connection pool still retains an open handle (for instance, in `hyper-util 0.1.19` legacy pools, `idle_timeout` defaults to 90s while `pool_timer` defaults to `None` unless configured).
