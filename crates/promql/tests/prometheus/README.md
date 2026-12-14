# Examples from Prometheus

`parse_test.go` is from [Prometheus](https://github.com/prometheus/prometheus) 3.17.0, commit
`09044a3c117f4690a75518ae0ef591a9c7181939`, where its path is `promql/parser/parse_test.go`. It is copied without any
change, together with the files `LICENSE` and `NOTICE` of the same commit.

These three files are under the Apache License 2.0, and not under the license of Nova. Only a test reads them:
[`prometheus_examples.rs`](../prometheus_examples.rs) compares what Nova understands with what Prometheus understands.
No program of Nova has any part of them.

To take over a newer version, replace all three from one commit, and change the version and the commit here, and the
version in `crates/promql/src/names.rs`. The test then shows what is different.
