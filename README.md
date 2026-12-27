# On the Bench - AI Gateway Benchmarks

[![Coverage](https://codecov.io/gh/GetBusbar/benchmarking/branch/dev/graph/badge.svg)](https://codecov.io/gh/GetBusbar/benchmarking)

> **Live board:** [onthebench.ai](https://onthebench.ai) - sortable tables, 8x6 protocol matrix, throughput frontiers, memory curves, methodology, and raw JSON/CSV downloads ([API docs](https://onthebench.ai/gateways/data)).

A fair, reproducible benchmark for self-hostable AI gateways. Every gateway runs on the same hardware class, against the same deterministic mock, under the same load generator and CPU pinning, using the same frozen measurement binaries. Every number on [onthebench.ai](https://onthebench.ai) regenerates directly from the committed JSON snapshots in [`results/snapshots/`](results/snapshots/).

- **No silent drops:** If a gateway cannot serve an ingress/egress pairing, the snapshot records `served: false` (or a specific absence reason) with the HTTP status and response evidence.
- **Neutral presentation:** Chart bars are coloured by implementation language, never by rank or vendor.
- **Pinned provenance:** Container gateways pin both tag and `@sha256` digest in [`gateways/<name>/definition.json`](gateways/); source-built gateways pin exact commits in `build.sh`. The measured build ref and frozen engine commit are stamped into every snapshot.
- **Open sponsorship:** On the Bench is built and maintained by the Busbar team, and Busbar is one of the entrants. Fairness is enforced structurally: one shared harness, zero per-gateway special-casing, full raw snapshots committed in the open. Read the code and re-run it yourself.

## The Field (14 Gateways, 208 Declared Cells)

Every gateway is evaluated across an **8x6 protocol matrix**: 48 pairs of what a client speaks against what an upstream speaks. OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, Gemini `generateContent`, Cohere Chat and Bedrock Converse are on both axes. AG-UI and the Vercel AI SDK's UI Message Stream are client-only, so they are rows and never columns. Both answer only as a stream, so those rows carry streaming numbers and no request-rate, latency or memory ones. Results taken before these two rows were added cover the first 36 pairs. Unsupported or untestable pairs are recorded without spending a measurement run; every declared supported cell runs the full latency, throughput frontier, CPU cost, streaming, and memory suite.

| Gateway | Language | Distribution | Declared Cells | Manifest |
| :--- | :--- | :--- | ---: | :--- |
| `agentgateway` | Rust | Container (digest-pinned) | 12 | [`gateways/agentgateway/`](gateways/agentgateway/) |
| `aisix` | Rust | Container (digest-pinned) | 13 | [`gateways/aisix/`](gateways/aisix/) |
| `apisix` | Other | Container (digest-pinned) | 5 | [`gateways/apisix/`](gateways/apisix/) |
| `bifrost` | Go | Container (digest-pinned) | 34 | [`gateways/bifrost/`](gateways/bifrost/) |
| `busbar` | Rust | Container (digest-pinned) | 36 | [`gateways/busbar/`](gateways/busbar/) |
| `choreolabs` | Go | Unpacked containers (digest-pinned) | 8 | [`gateways/choreolabs/`](gateways/choreolabs/) |
| `gomodel` | Go | Container (digest-pinned) | 15 | [`gateways/gomodel/`](gateways/gomodel/) |
| `higress` | Other | Container (digest-pinned) | 13 | [`gateways/higress/`](gateways/higress/) |
| `kaeso` | Rust | Container (digest-pinned) | 20 | [`gateways/kaeso/`](gateways/kaeso/) |
| `kong` | Other | Container (digest-pinned) | 7 | [`gateways/kong/`](gateways/kong/) |
| `litellm-python` | Python | Container (digest-pinned) | 26 | [`gateways/litellm-python/`](gateways/litellm-python/) |
| `litellm-rust` | Rust | Source (commit-pinned) | 1 | [`gateways/litellm-rust/`](gateways/litellm-rust/) |
| `plano` | Rust | Container (digest-pinned) | 7 | [`gateways/plano/`](gateways/plano/) |
| `portkey` | Node | Container (digest-pinned) | 11 | [`gateways/portkey/`](gateways/portkey/) |
| **Total** | | | **208** | |

`helicone`, `one-api` and `tensorzero` are archived ([`gateways/archived/`](gateways/archived/)): they are not measured again, and their last results stay on [onthebench.ai/gateways/archived](https://onthebench.ai/gateways/archived).

Add a gateway or update how yours is configured by opening a PR with a [`gateways/<name>/definition.json`](gateways/README.md) manifest.

## Hardware & Isolation Methodology

Every measurement runs on a dedicated AWS **`m7g.4xlarge`** Graviton3 instance (ARM64, 16 physical cores, no hyperthreading, Ubuntu 24.04). `run-on-ec2.sh` can also run on Intel `m7i.4xlarge` (`ARCH=x86`), and the architecture and instance type are stamped into every snapshot so results across architectures are never conflated.

| Core Pin | Component | Enforcement |
| :--- | :--- | :--- |
| **Cores `0-3`** (4 cores) | Gateway under test (`m7g.xlarge`-class slice) | Docker `--cpuset-cpus=0-3` / `taskset` |
| **Cores `4-9`** (6 cores) | Load generator (`otb loadgen`) | `taskset` |
| **Cores `10-15`** (6 cores) | Deterministic Rust mock (`mock/`) | `taskset` |

- **Zero noisy-neighbor contention:** All traffic stays on loopback; the load generator and mock cannot starve the gateway or bottleneck it.
- **Box qualification:** Before measuring any gateway, each fresh EC2 instance qualifies itself against the frozen rig calibration baseline. Out-of-band boxes are rejected rather than polluting the dataset.
- **Clean teardown:** Runners terminate boxes after harvesting results and arm a maximum-lifetime shutdown backstop.

## What It Measures

Every served cell records the following, except that the two client-only rows record streaming only:

- **Protocol capability & translation honesty:** Each ingress/egress pair is probed against the deterministic 6-protocol mock (`mock/`). Any gateway that proxies an ingress path verbatim instead of translating is rejected by the untranslated-passthrough guard. Bedrock endpoints requiring AWS SigV4 that reply `401`/`403` to bearer probes record `"unprobed_auth"` rather than a false negative.
- **Added latency (us):** `gateway p99 - direct-to-mock p99` at concurrency 1 against a zero-delay mock, reported in microseconds so sub-millisecond overhead stays visible.
- **Throughput frontier (req/s):** Six monotone tail-latency bounds (**1 ms, 5 ms, 10 ms, 50 ms, 100 ms**, and **unbounded**) extracted from one concurrency sweep. Each bound reports the highest rate at a concurrency whose p99 stayed under the bound with no failed requests, where each concurrency is read as the median of its windows (so a minority of its windows may have failed requests), alongside every raw sweep rung and the actual observed tail. Rig-side socket/descriptor limits are detected and discarded rather than blamed on the gateway.
- **CPU cost per request (us CPU/req):** User plus system CPU time across the gateway's full process tree over a matched-concurrency load window, divided by completed requests, published alongside pinned-core utilization. Any window with request failures or major page faults withholds cost rather than publishing misleading numbers.
- **Streaming overhead:** Against a paced mock stream (64 content deltas at 20 ms intervals) in the upstream provider's own framing, for OpenAI, Anthropic, AG-UI and UI Message Stream clients:
  - **Added TTFT (us):** First-event time minus direct-to-mock at concurrency 1.
  - **Added inter-frame latency (us):** p50/p99 per-frame gap minus direct-to-mock.
  - **Streams sustained:** Highest concurrency where every expected content frame arrives, no stream stalls past 10x the mock's pacing interval, and stream error rate stays under 0.1%. Gateways that buffer or cannot be streamed cleanly record an explicit `Absent` reason (such as `"untestable"` or `"rig_limited"`) instead of a bare `false`.
- **Per-cell memory lifecycle:** Each served cell cold-starts the gateway, samples **cold idle RSS** before any traffic, runs an identical fixed load (concurrency 32 for 300 s) to measure **steady-state RSS** and trailing-60 s plateau status (or leak **growth rate in MiB/min** if not plateaued), then samples **recovered RSS** after load stops. Unreadable RSS is recorded as `null`, never fabricated as `0`.

## Frozen Instrument (`ENGINE_PIN` & `rig/frozen/`)

Every row on [onthebench.ai](https://onthebench.ai) is measured by the exact `otb` and `mock` binary commit pinned in [`ENGINE_PIN`](ENGINE_PIN) and archived in [`rig/frozen/`](rig/frozen/).

- **Single-gateway reruns stay comparable:** Updating a gateway image digest, adding a gateway, or re-measuring one row uses the same frozen binaries without invalidating the rest of the field.
- **Instrument changes are explicit:** `run-on-ec2.sh` refuses to launch if `engine/` or `mock/` diverges from `ENGINE_PIN`. Changing the measurement engine itself requires rebuilding the frozen rig and running a new field-wide sweep.

Extract a frozen rig archive into a working directory (alongside `engine-commit` and `SHA256SUMS`) and verify it before running:

```sh
python3 lib/verify_rig.py /path/to/rig "$(head -n1 ENGINE_PIN)" arm64
```

See [`rig/frozen/README.md`](rig/frozen/README.md) for full frozen-rig and AWS SDK credential setup details.

## Running Benchmarks

### Prerequisites

- **Cloud runs:** Bash 5.1+ (macOS ships 3.2; put a newer one on `PATH`), `ssh`, `rsync`, and a Python 3 virtual environment with [`lib/aws-sdk-requirements.txt`](lib/aws-sdk-requirements.txt) installed. Point `OTB_AWS_PYTHON` at that interpreter, set `OTB_AWS_ACCOUNT_ID` explicitly, and authenticate via `OTB_AWS_PROFILE`, standard AWS SDK environment credentials, or an authorized workload role. No credentials belong in the repo.
- **Local / source runs:** Rust (`cargo`), Docker and Python 3. `litellm-rust` is built from source and `choreolabs` is unpacked from its two images; their `build.sh` installs the packages it needs with `apt-get`, so those two need Debian or Ubuntu with passwordless `sudo`.

### 1. Run One Box per Gateway (`run-field.py` / `run-on-ec2.sh`)

`run-field.py` queries live on-demand EC2 prices, creates and tears down isolated run-owned networking, verifies STS account identity, and launches one dedicated `m7g.4xlarge` per gateway:

```sh
git clone https://github.com/GetBusbar/benchmarking && cd benchmarking

export OTB_AWS_ACCOUNT_ID=YOUR_ACCOUNT_ID
export OTB_AWS_PROFILE=YOUR_PROFILE
export OTB_AWS_PYTHON=/path/to/venv/bin/python

# Full field (one box per gateway)
"$OTB_AWS_PYTHON" run-field.py --placement same-region \
  --state-dir /path/to/private-state \
  --rig-dir /path/to/verified-rig

# Rerun one or more gateways on the same frozen instrument
"$OTB_AWS_PYTHON" run-field.py busbar bifrost --placement same-region \
  --state-dir /path/to/private-state \
  --rig-dir /path/to/verified-rig
```

You can also invoke the lower-level launcher directly when managing your own region/network:

```sh
BENCH_RIG_DIR=/path/to/verified-rig ./run-on-ec2.sh busbar          # one gateway
BENCH_RIG_DIR=/path/to/verified-rig ./run-on-ec2.sh                 # all gateways
BENCH_RIG_DIR=/path/to/verified-rig ./run-on-ec2.sh harvest         # harvest leftover boxes
BENCH_RIG_DIR=/path/to/verified-rig ./run-on-ec2.sh kill            # terminate all boxes
```

### 2. Run Parallel Per-Cell (`--placement per-cell` & `OTB_CELLS`)

A single gateway serving the whole grid takes several hours sequentially on one box. Per-cell mode gives every measured cell its own fresh `m7g.4xlarge` box, schedules batches within your regional EC2 vCPU quota (`L-1216C47A`), and merges each gateway's pieces back into a single snapshot via [`lib/merge_cells.py`](lib/merge_cells.py). See [`docs/per-cell-boxes.md`](docs/per-cell-boxes.md) for full methodology and disclosure notes.

```sh
# Dry-run the per-cell batch schedule and estimated cost without calling AWS
python3 run-field.py --placement per-cell --dry-run --quota-vcpus 1024 --hour-usd 0.68

# Run every gateway's cells in quota-sized batches
"$OTB_AWS_PYTHON" run-field.py --placement per-cell \
  --state-dir /path/to/private-state \
  --rig-dir /path/to/verified-rig

# Test a candidate container image on selected cells (writes to results/candidates/, never results/snapshots/)
"$OTB_AWS_PYTHON" run-field.py busbar --placement per-cell \
  --cells "openai>openai,anthropic>openai" \
  --candidate-image getbusbar/busbar:latest \
  --state-dir /path/to/private-state \
  --rig-dir /path/to/verified-rig
```

To re-measure selected cells on one box:

```sh
PUBLISH=0 \
BENCH_RIG_DIR=/path/to/verified-rig \
OTB_CELLS="openai>openai" \
  ./run-on-ec2.sh busbar
```

`PUBLISH=0` leaves the scoped snapshot uncommitted in `results/snapshots/`: add `"scoped_rerun": true` to it before committing it, because one unmarked partial snapshot makes `site/gen-data.mjs` fail the whole site build. There is nothing to merge: the site layers it over the gateway's newest full run.

`run-field.py` merges the pieces of a per-cell run. To merge a complete set by hand:

```sh
python3 lib/merge_cells.py --out-dir results/snapshots results/cells/RUN_ID/busbar/*/result_busbar_*.json
```

The merge refuses an incomplete grid. `--partial` allows one; write that output somewhere other than `results/snapshots/`.

### 3. Parallel Orchestrator & Fast-Boot Environment Knobs

When fanning out concurrent workers (for example from a CI matrix or parallel batch runner) in the same AWS account and region, `run-on-ec2.sh` and `run-field.py` accept these optional environment overrides:

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `BENCH_KEY_NAME` | `gateway-bench-key` | Per-worker EC2 SSH keypair name so parallel boxes never overwrite each other's keypair. Allowed chars: `A-Za-z0-9._-`. |
| `BENCH_AMI_ID` | Canonical Ubuntu 24.04 SSM AMI | Pin a custom AMI ID (for example a pre-baked ARM64 AMI with Docker and build dependencies preinstalled). |
| `BENCH_PREBAKED_AMI` | `0` | Set to `1` alongside `BENCH_AMI_ID` to skip `apt` / Docker bootstrap on boot. If a required tool is missing on the box, it falls back to full provisioning and says so in the log. |
| `BENCH_VPC_ID` / `BENCH_SUBNET_ID` | Run-owned VPC per invocation | Place concurrent workers into a pre-created shared VPC and subnet instead of allocating a VPC per box. |
| `OTB_CELLS` | Unset (all declared cells) | Comma-separated `ingress>egress` cells to execute on this box (e.g. `openai>openai`). |
| `ARCH` | `arm64` | `run-on-ec2.sh` only: `arm64` (`m7g.4xlarge`), `x86` (`m7i.4xlarge`) or `amd` (`m7a.4xlarge`). `run-field.py` always launches `m7g.4xlarge`; do not set `ARCH` for it. |

## Website, Data & Local Verification

The website at [onthebench.ai](https://onthebench.ai) is generated directly from this repository (`site/gen-data.mjs` projects committed snapshots; `site/build.mjs` validates the bundle and renders static HTML, Markdown, CSV, JSON, schemas, and immutable raw runs). No benchmark rerun is needed for website-only changes.

```sh
# Build, verify, and preview the website locally
npm ci --prefix site --ignore-scripts
node site/build.mjs "$PWD" /tmp/otb-site
OTB_TEST_ARTIFACT=/tmp/otb-site node --test site/publishing.test.mjs
node site/serve.mjs /tmp/otb-site

# Run the Python and shell harness tests, as CI does
bash lib/run_tests.sh
```

## Contributing & Licenses

- **Add or fix a gateway:** See [`gateways/README.md`](gateways/README.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md).
- **Security disclosures:** See [`SECURITY.md`](SECURITY.md).
- **Code license:** [`LICENSE`](LICENSE) (Apache 2.0).
- **Benchmark dataset license:** [`DATA-LICENSE.md`](DATA-LICENSE.md).

## Production & Publication

Production is built from `main`, including its committed results and full Git history.
The `deploy-website` GitHub workflow publishes it on every push to `main` that changes results,
gateways or the site, nightly (which also refreshes the GitHub star counts), and on demand. It
checks out `main`, runs the checks, and invokes `site/publish.mjs`. The publisher deploys a Worker with static assets
on `onthebench.ai/*`; it does not deploy a JavaScript-only Pages shell. The existing analytics
relay routes remain separate. `site/wrangler.jsonc` declares the route and the `PUBLICATIONS`
KV namespace, which retains immutable dataset versions across deployments. Exact raw run
versions are recovered from Git history and addressed by SHA-256.

The `verify` workflow runs the full site suites against the generated artifact, validates every
gateway with the frozen native glibc engine and runs the auditors on every push to `dev`, `qa` or `main`
and on every pull request.
The engine itself is built and tested only on request, by the `verify-engine` workflow at an exact
commit. Production promotion follows the repository's protected-branch approval policy.
