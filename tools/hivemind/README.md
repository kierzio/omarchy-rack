# hivemind

Run one llama.cpp model across the machines on your LAN: Linux boxes with NVIDIA
GPUs and Apple Silicon Macs. hivemind finds peers, works out the offload flags,
supervises `llama-server` and serves an OpenAI-compatible API.

llama.cpp does the inference. hivemind does discovery, planning, supervision and
proxying.

> **Security:** llama.cpp's `rpc-server` has no authentication or encryption, and
> discovery beacons are unsigned. Run a cluster only on a network you trust. See
> [Security](#security).

## Requirements

- Rust 1.88 or newer (stable).
- llama.cpp. **Using remote peers requires a build with `-DGGML_RPC=ON` on every
  machine**, at the same commit. `hivemind status` says whether yours has it.

  ```sh
  cmake -S llama.cpp -B llama.cpp/build -DGGML_CUDA=ON -DGGML_RPC=ON
  cmake --build llama.cpp/build -j 4
  ```

  Put `llama-server` (and `rpc-server` on workers) in `PATH` or `~/.local/bin`.
- Optional: Avahi (`avahi-browse`, `avahi-publish-service`) for mDNS discovery.

## Install

```sh
cargo build --release
install -m 755 target/release/hivemind ~/.local/bin/
```

## Quick start

```sh
# Head node: see what you have and what the planner would do.
hivemind status
hivemind plan --model /path/to/model.gguf

# Another Linux machine:
hivemind worker

# A Mac: generate a bootstrap script (instructions are at its top).
hivemind init-mac > init-mac.sh

# Head node: serve the model on http://127.0.0.1:8090/v1
hivemind serve --model /path/to/model.gguf
```

## Commands

All commands accept `--json` and `--config <path>`.

| Command | Purpose |
|---|---|
| `status [--timeout-ms 1500]` | Local hardware, llama.cpp capabilities, proxy, peers |
| `scan [--timeout-ms 1500]` | Discover workers |
| `plan --model <gguf> [--ctx 32768] [--rpc-nodes host:port[=16G],...]` | Print the `llama-server` command |
| `worker [--port 50052]` | Run `rpc-server` and advertise this machine |
| `serve [--port 8090] [--model <gguf>] [--ctx N]` | Proxy, plus a supervised backend with `--model` |
| `init-mac` | Print the macOS worker bootstrap script |

Without `--model` (and without `model` in the config), `serve` forwards to a
`llama-server` you run yourself (`upstream_url`, default `http://127.0.0.1:8080`).

### HTTP API (loopback only)

| Route | Result |
|---|---|
| `GET /health` | Proxy and backend state |
| `GET /hivemind/status` | Cluster state and active plan |
| `GET /hivemind/nodes` | Local node and peers, with `in_plan` |
| `GET /v1/models` | Backend's models, or the planned one |
| `POST /v1/chat/completions` | Forwarded, streaming included; JSON 503 if no backend |

## How planning works

1. **Shards.** Any `-00001-of-00002.gguf` file finds its siblings. A missing one
   is an error.
2. **Sizes.** Tensor sizes are read from the GGUF headers and split per layer
   into routed MoE experts and everything else. Non-GGUF files fall back to file
   size.
3. **Capacity.** Free VRAM (NVML) or the Metal working-set budget, minus
   `vram_reserve_mb` and `compute_reserve_mb`. The KV cache is counted per
   attention layer, so recurrent layers in hybrid models cost nothing.
4. **Split.** llama.cpp orders RPC peers before local GPUs. `--tensor-split` is
   the number of layers per device, proportional to capacity and never above it.
5. **PLE engram models** (Qwen 4 and similar) always get
   `-ot per_layer_token_embd=CPU` and `--load-mode mmap`, so the table is paged
   from NVMe even when RPC devices are present.
6. **Experts.** If the weights do not fit, routed experts move to the CPU. With
   no peers, all of them do (`\.ffn_.*_exps\.=CPU`). With peers, each device
   keeps as many expert layers as it can hold (`expert_placement`).
7. **Dense models** that do not fit are partially offloaded with a smaller `-ngl`.

Figures are estimates. If llama.cpp runs out of memory, raise the reserves.
Planning uses the VRAM that is free *now*, so close other GPU programs first.

## Failover

Workers beacon every 2 s and say goodbye on a clean shutdown. A peer that sleeps
or unplugs expires after `peer_ttl_secs`. `serve --model` then recalculates the
plan without it and restarts `llama-server`. Requests in flight fail, and new
ones get a 503 until the model has loaded again.

A returning or new peer is used after `serve` restarts, or immediately with
`replan_on_join = true`.

## Configuration

`~/.config/hivemind/config.toml` is optional. Unknown keys are rejected.
Defaults:

```toml
discovery_port = 49152
multicast_addr = "239.255.72.77"
beacon_interval_ms = 2000
peer_ttl_secs = 8
rpc_port = 50052
# rpc_bind = "192.168.1.10"      # default: the private address on the default route
proxy_port = 8090
upstream_url = "http://127.0.0.1:8080"
# llama_server = "/opt/llama.cpp/bin/llama-server"
# rpc_server = "/opt/llama.cpp/bin/rpc-server"
# model = "/path/to/model.gguf"
ctx = 32768
vram_reserve_mb = 768
compute_reserve_mb = 512
cache_type = "f16"               # f16, q8_0 or q4_0
expert_placement = "auto"        # auto, cpu or overflow
use_cpu_peers = false
allowed_peers = []               # e.g. ["192.168.1.20"]; empty allows any private address
replan_on_join = false
default_peer_vram_mb = 8192      # for --rpc-nodes entries with no size and no beacon
avahi = true
extra_server_args = []           # e.g. ["--jinja", "-fa", "on"]
```

## Firewall

| Where | Allow inbound |
|---|---|
| Head and workers | UDP 49152 (beacons), UDP 5353 (mDNS) |
| Workers | TCP 50052 (RPC) |

With ufw, limited to a typical home subnet:

```sh
sudo ufw allow from 192.168.1.0/24 to any port 49152 proto udp
sudo ufw allow from 192.168.1.0/24 to any port 50052 proto tcp   # workers only
```

## Security

- Anyone who can reach `rpc-server` can use, and potentially compromise, that
  machine. `worker` binds to a private LAN address by default.
- Zero-config discovery means any device on the LAN can announce itself and
  receive part of your model's computation, including data derived from your
  prompts. Set `allowed_peers` to restrict which addresses are used.
- Peers with public addresses are never picked up automatically.
- The proxy listens on `127.0.0.1` only, checks the `Host` header and requires
  JSON requests.

## Limitations

- Each remote peer is treated as a single GPU.
- IPv4 discovery only.
- CPU-only peers are ignored unless `use_cpu_peers = true`.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

MIT
