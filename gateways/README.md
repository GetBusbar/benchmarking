# Gateways — drop-in benchmark targets

A gateway is a directory. Drop it in and it appears everywhere; delete it and it disappears. Nothing
else in the tree learns its name.

```
gateways/<name>/
  definition.json     what the harness needs to know           REQUIRED
  env                 environment the gateway process gets      if it needs one
  headers.json        headers that select its upstreams         if it routes by header
  inbound.json        its AG-UI and UI Message Stream rows      REQUIRED for a published run
  <its own config>    whatever file the gateway itself reads    if it reads one
```

`definition.json` and `inbound.json` describe every entrant. Some need only one more file (`env`
or `headers.json`); another needs a dozen. The count is decided by the gateway, not by us.

## definition.json

The same shape for every entrant, so two gateways can be compared by reading them side by side.

```json
{
  "name": "example",
  "display": "Example",
  "lang": "Rust",
  "class": "AI gateway",
  "repo": "https://github.com/example/example",
  "port": 8080,
  "path": "/v1/chat/completions",
  "model": "gpt-4o-mini",
  "auth": "dummy",
  "egress": ["openai", "anthropic"],
  "runtime": { "kind": "docker", "container": "example-bench" },
  "launch": { "kind": "docker", "image": "example/example:1.2.3", "args": [], "mounts": [] },
  "companions": [],
  "config_files": [],
  "constants": {},
  "config": []
}
```

`companions` is an optional list of third-party containers (such as a database or cache) that a
gateway requires to boot and serve requests. The harness pulls their images before DNS isolation,
starts them in declaration order BEFORE the gateway, waits on each companion's `healthcheck`
(`exec`, `tcp`, or `docker_health`), and stops them in reverse order AFTER the gateway (including
on errors, cold restarts, and signals). Every companion is pinned strictly to the gateway's own
CPU core set (`--cpuset-cpus`), never to the mock's or load generator's cores, and its memory and
CPU are summed together with the gateway's process tree so the full operational cost of running
the entrant is measured. Companions cannot declare cores of their own. A companion's image is pinned
by digest (`image@sha256:...`), and a `tcp` healthcheck probes the companion's declared `port`.

`runtime` is the gateway's identity, declared **once**. Every memory reader, the readiness check and
the stop path derive from it, so the thing that gets started, the thing that gets measured and the
thing that gets stopped cannot be three different processes. Three manifests once drifted here and
published a gateway's idle memory from one process tree beside its peak from another.

`launch` is `docker` (an image) or `native` (a process run directly on the box). Prefer, in order: the
project's **official image**, then a **binary the project publishes**, then a **build from a pinned
commit**. The first two are the project's own artifact; the third makes our build flags part of their
number, so it is the fallback for a project that publishes neither for the box's architecture.

`egress` lists the upstream dialects this gateway is configured for. It is **not** a capability
claim. The researched `matrix` declares supported pairings: `1` cells are probed and `0` cells are
reported unsupported without probing. A supported cell that fails stays a failure, including a
404 or 501 response. `untestable` identifies rig limitations separately. Without a declared matrix,
every cell is probed; the response status alone does not establish product support.

## inbound.json

The matrix rows for the two protocols only a client speaks: `ag-ui` (AG-UI 1.0,
`POST /v1/ag-ui/{model}`) and `ui-message-stream` (what the Vercel AI SDK's `useChat` speaks,
`POST /v1/ui-message-stream/{model}`). Each row is six characters in the same upstream order as
`matrix`, and `note` is the evidence a reader sees on the `0` cells:

```json
{
  "matrix": { "ag-ui": "000000", "ui-message-stream": "000000" },
  "note": "No AG-UI and no UI Message Stream client endpoint. How that was checked, and at which version."
}
```

A gateway that serves either at another path declares it in `cell_paths`, for example
`"ag-ui>openai": "/agents/run"`. An unsupported row is never probed and is shown as not declared, not as
a failure. The rows are in their own file because an older pinned engine refuses a `matrix` that is not
six rows.

## env

`KEY=value`, one per line. Parsed, never executed.

```
BENCH_MOCK_KEY=dummy
-EXAMPLE_REPO
```

**Do not set a runtime's thread-count variable here.** `GOMAXPROCS`, `UV_THREADPOOL_SIZE`,
`RAYON_NUM_THREADS` and `OMP_NUM_THREADS` are set centrally by the harness for every gateway, from
the size of the core range it pinned, and its values are appended after this file's so a gateway
cannot override them (`manifest.rs`'s `pinned_parallelism`). The harness decides how many cores a
gateway gets, so the harness states it, identically, everywhere. A per-gateway copy is at best
redundant and at worst an invitation to tune one entrant's scheduler against the others.

A gateway whose runtime has its OWN differently-named knob does declare it here with `{NCORE}` (a
vendor-prefixed nginx worker count, say), because naming one entrant's variable in shared code would
put per-gateway logic in the one place that must not have any. That is the only case.

A leading `-` **removes** a variable from the environment the gateway inherits. That is not tidiness:
one entrant's config loader claims every variable sharing its prefix and rejects unknown fields, so
the harness's own override variables killed config load before the port bound. The process is
backgrounded, so the launch still reported success and the only symptom was a port that never
listened — thirty six cells lost to a variable name.

## headers.json

Only if the gateway selects its upstream from a request header. Keyed by **egress column**:

```json
{
  "anthropic": ["x-llm-provider: anthropic"],
  "gemini":    ["x-llm-provider: gemini"]
}
```

Authentication headers do **not** go here. What the client sends to authenticate is decided by the
**ingress dialect** and is identical for every gateway: anthropic ingress uses `x-api-key` and
`anthropic-version`, gemini uses `x-goog-api-key`, the rest use `authorization: Bearer`. That lives
in the engine, once, so a copy per gateway cannot drift.

## The gateway's own config

If the gateway reads a config file, write a **template** beside it, named after the file it produces
with `.tmpl` appended: `config.gen.yaml.tmpl` produces `config.gen.yaml`. Keep it in the gateway's
own format. It is the artifact the gateway actually boots on, and the fairness rule is about its
contents, so it has to stay readable and diffable.

Declare it in `definition.json`:

```json
"config_files": [{ "template": "config.gen.yaml.tmpl", "output": "config.gen.yaml" }]
```

and mount, or point at, the **output** in `launch`.

### Placeholders

The harness supplies these, resolved when the gateway starts:

| | |
|---|---|
| `{MOCK_PORT}` | the mock upstream's port |
| `{GW_PORT}` | the port this gateway is driven on |
| `{GW_MODEL}` | the model name the client sends |
| `{GW_AUTH}` | the credential the client sends |
| `{GW_DIR}` | this directory, absolute |
| `{CORES}` | the CPU list the gateway is pinned to |
| `{NCORE}` | how many cores that is |

Anything else goes in `constants` and is referred to by the same syntax. Declare a value **once**
there and refer to it from every template that needs it — a model name spelled in a route and again
in a probe path is how a previous version lost a whole egress column when the two drifted.

A `{NAME}` the harness cannot supply is a **hard error**, not passed through. A gateway booting with
a literal `{MOCK_PORT}` in an upstream URL fails in a way that looks like the gateway being broken.
For a literal brace — some config formats use them, and a comment may document a URL shape — write
`{{` and `}}`.

## Rules

Your gateway's name must not appear anywhere outside its own directory, **including in comments**.
No automated check enforces this, so review has to. Anything outside that needs to know about your
gateway discovers it by reading this directory.

Its config must be the **bare minimum required to run**. Every setting declared in `config` names
which of four necessities justifies it, and a setting that merely turns a feature on has no way to be
declared. That is the point.

## Checking it

```
otb validate gateways/<name>           # everything wrong with your setup, in one pass
otb validate                           # the whole field
otb run gateways/<name> <mock ip:port> # launch it, measure it, stop it
```

CI runs `otb validate` over the whole field on every pull request (the `verify` workflow), with the
frozen engine named in `ENGINE_PIN`.

`validate` reports ALL problems at once rather than the first, and every message says what to do
about it. It catches the mistakes that otherwise show up as a container which starts and immediately
exits — a declared template that is not there, a placeholder the harness cannot supply, a mount
pointing at a file nothing renders, a header keyed by a dialect this benchmark does not speak. Run
it before you run anything else.
