# Contributing to On the Bench

Thanks for helping make AI gateway benchmarks fairer. The most useful contributions are:

- **Fix how we run your gateway.** If a gateway is configured wrongly, pinned to the wrong version or
  missing a protocol it supports, open a [config correction](https://github.com/GetBusbar/benchmarking/issues/new?template=config-correction.yml)
  or send a pull request against its `gateways/<name>/` directory.
- **Add a gateway.** A gateway is one directory. See [gateways/README.md](gateways/README.md) for the
  manifest format and the fairness rules, then open an [add-a-gateway issue](https://github.com/GetBusbar/benchmarking/issues/new?template=new-gateway.yml)
  or a pull request.
- **Report a bug** in the harness, the auditors or the website with the [bug report form](https://github.com/GetBusbar/benchmarking/issues/new?template=bug-report.yml).
- **Questions and ideas** go to [Discussions](https://github.com/GetBusbar/benchmarking/discussions).

## Ground rules

- **No special cases.** One shared harness drives every gateway. A gateway's name may not appear
  outside its own directory, and its configuration is the bare minimum needed to boot, point its
  upstreams at the mock, expose the protocols being measured, and bind the pinned port and cores.
  Every setting is justified in the gateway's `why` file.
- **Pin everything.** Images by digest, source builds by commit.
- **Never edit results by hand.** Numbers come only from runs of the frozen engine named in
  `ENGINE_PIN`. A gateway change is re-measured on that same engine; an engine change is a
  board-wide re-run.
- **Show evidence.** A protocol pair marked supported cites the source and a correctness preflight
  (see `results/diagnostics/refresh-configuration/`).

## Pull requests

Target the `dev` branch. Before opening one:

```sh
otb validate gateways/<name>      # manifest, templates and placeholders, all problems at once
```

`otb` is the frozen engine binary in `rig/frozen/<commit>/` (gunzip it), or build it from `engine/`.
CI runs the website suites, validates every gateway against the frozen engine and runs the
auditors' self-tests on every pull request.

By contributing you agree that your contributions are licensed under the
[Apache License 2.0](LICENSE) (code) and, for measurements and dataset content,
[CC BY 4.0](DATA-LICENSE.md).
