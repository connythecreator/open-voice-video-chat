# Benchmark results

This directory receives one `<UTC timestamp>/` directory per run of
`ovvc-bench`, each holding:

* `result.json` — machine-readable result (schema version 1);
* `summary.md` — the same observations as a Markdown summary.

Generated result directories are ignored by git; this README is the only
checked-in file here. There is deliberately no committed sample result that
could be mistaken for a current measurement. Run the harness on the commit you
care about:

```sh
cargo run --release -p ovvc-bench -- run --mode smoke
```

See `benchmarks/README.md` for the methodology, flags, hardware caveat and the
list of what the harness does not measure.
