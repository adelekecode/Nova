//! What programs for Prometheus get to see, without a server.

use std::time::Duration;

use nova_engine::{
    Engine, EngineLimits, MemoryLimits, Metrics, Rollup, RollupFunctions, RollupOutput,
};
use nova_prometheus_api::{Context, Endpoint, Request};
use nova_query::{Cancellation, Limits};
use nova_storage::{Segment, Wal};
use nova_types::{Point, Retention, SeriesKey};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

/// When the requests arrive, in milliseconds.
const NOW: i64 = 1_700_000_100_000;
/// Says that a series ended. Prometheus writes it when a program is gone.
const STALE_MARKER: u64 = 0x7ff0_0000_0000_0002;

struct Nova {
    engine: Engine,
    limits: Limits,
    directory: TempDir,
}

/// The status, what Prometheus calls the error, and the text.
type Refused = (u16, String, String);

impl Nova {
    fn new() -> Self {
        Self::with_segments(1_000_000)
    }

    /// Moves points to disk once there are this many.
    fn with_segments(segment_points: usize) -> Self {
        Self::open(tempdir().unwrap(), segment_points)
    }

    fn open(directory: TempDir, segment_points: usize) -> Self {
        let limits = EngineLimits {
            memory: MemoryLimits {
                segment_points,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        };
        Self {
            engine: Engine::open_with_limits(directory.path(), limits).unwrap(),
            limits: Limits::default(),
            directory,
        }
    }

    /// Writes points with times in seconds before [`NOW`].
    fn write(&self, series: &str, points: &[(i64, f64)]) {
        let key: SeriesKey = series.parse().unwrap();
        let points = points.iter();
        let points = points.map(|(age, value)| (key.clone(), Point::new(NOW - age * 1000, *value)));
        self.engine.write_batch(points.collect::<Vec<_>>()).unwrap();
    }

    fn ask(&self, path: &str, parameters: &[(&str, &str)]) -> Result<Value, Refused> {
        self.ask_for(path, parameters, None)
    }

    /// Asks for a user who may only use the metrics that `metrics` accepts.
    fn ask_for(
        &self,
        path: &str,
        parameters: &[(&str, &str)],
        metrics: Option<Metrics<'_>>,
    ) -> Result<Value, Refused> {
        let endpoint = Endpoint::find(path).expect("a known path");
        let parameters = parameters.iter();
        let parameters = parameters.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let parameters: Vec<_> = parameters.collect();
        let cancellation = Cancellation::new();
        let answer = Request::read(endpoint, &parameters, NOW).and_then(|request| {
            let limits = Limits {
                timeout: request.timeout().unwrap_or(self.limits.timeout),
                ..self.limits
            };
            request.answer(&Context {
                engine: &self.engine,
                limits: &limits,
                cancellation: &cancellation,
                max_text_bytes: 4096,
                metrics,
            })
        });
        match answer {
            Ok(answer) => {
                let answer: Value = serde_json::from_str(&answer.body).unwrap();
                assert_eq!(answer["status"], "success");
                Ok(answer)
            }
            Err(failure) => {
                let body: Value = serde_json::from_str(&failure.body()).unwrap();
                assert_eq!(body["status"], "error");
                let text = |name: &str| body[name].as_str().unwrap().to_owned();
                Err((failure.status, text("errorType"), text("error")))
            }
        }
    }

    fn data(&self, path: &str, parameters: &[(&str, &str)]) -> Value {
        let mut answer = self.ask(path, parameters).unwrap();
        assert!(answer.get("warnings").is_none(), "{answer}");
        answer["data"].take()
    }

    /// Returns the result of a query for now.
    fn now(&self, query: &str) -> Value {
        self.data("/api/v1/query", &[("query", query)])["result"].take()
    }

    fn refusal(&self, path: &str, parameters: &[(&str, &str)]) -> Refused {
        self.ask(path, parameters).unwrap_err()
    }
}

#[test]
fn grafana_can_test_the_connection_of_an_empty_database() {
    let nova = Nova::new();
    let answer = nova.data("/api/v1/query", &[("query", "1+1"), ("time", "4")]);
    assert_eq!(answer, json!({"resultType": "scalar", "result": [4, "2"]}));
    let info = nova.data("/api/v1/status/buildinfo", &[]);
    assert_eq!(info["version"], "3.17.0");
    assert!(info["revision"].as_str().unwrap().starts_with("Nova "));
    // Grafana would take this for another server.
    assert!(info.get("features").is_none());
    assert_eq!(nova.data("/api/v1/metadata", &[]), json!({}));
    assert_eq!(nova.data("/api/v1/rules", &[]), json!({"groups": []}));
    assert_eq!(nova.data("/api/v1/labels", &[]), json!([]));
    assert_eq!(nova.data("/api/v1/label/job/values", &[]), json!([]));
    assert_eq!(nova.now("up"), json!([]));
}

#[test]
fn a_query_for_one_time_returns_the_newest_values() {
    let nova = Nova::new();
    nova.write(r#"cpu{host="b"}"#, &[(120, 1.0), (60, 2.5)]);
    nova.write(r#"cpu{host="a"}"#, &[(10, f64::NAN)]);
    nova.write(r#"cpu{host="c"}"#, &[(301, 1.0)]);
    nova.write(r#"cpu{host="d"}"#, &[(-1, 1.0)]);
    let now = NOW / 1000;
    assert_eq!(
        nova.now("cpu"),
        json!([
            {"metric": {"__name__": "cpu", "host": "a"}, "value": [now, "NaN"]},
            {"metric": {"__name__": "cpu", "host": "b"}, "value": [now, "2.5"]},
        ])
    );
    assert_eq!(
        nova.now("cpu{host=\"b\"} / 0"),
        json!([{"metric": {"host": "b"}, "value": [now, "+Inf"]}])
    );
    for (time, expected) in [
        ("1700000040", json!("2.5")),
        ("1700000039.999", json!("1")),
        ("2023-11-14T22:14:00Z", json!("2.5")),
        ("", json!("2.5")),
    ] {
        let parameters = [("query", "cpu{host=\"b\"}"), ("time", time)];
        let answer = nova.data("/api/v1/query", &parameters);
        assert_eq!(answer["resultType"], "vector");
        assert_eq!(answer["result"][0]["value"][1], expected, "{time}");
    }
}

#[test]
fn a_query_for_a_range_returns_one_value_for_each_step() {
    let nova = Nova::new();
    let points: Vec<_> = (0..10_i32)
        .map(|step| (i64::from(90 - 10 * step), f64::from(step) * 5.0))
        .collect();
    nova.write(r#"requests{host="a"}"#, &points);
    nova.write(r#"requests{host="b"}"#, &[(40, 7.0)]);
    let ask = |query: &str, step: &str| {
        let parameters = [
            ("query", query),
            ("start", "1700000040"),
            ("end", "1700000100"),
            ("step", step),
        ];
        nova.data("/api/v1/query_range", &parameters)
    };
    assert_eq!(
        ask("requests", "30s"),
        json!({"resultType": "matrix", "result": [
            {"metric": {"__name__": "requests", "host": "a"}, "values": [
                [1_700_000_040, "15"], [1_700_000_070, "30"], [1_700_000_100, "45"],
            ]},
            {"metric": {"__name__": "requests", "host": "b"}, "values": [
                [1_700_000_070, "7"], [1_700_000_100, "7"],
            ]},
        ]})
    );
    assert_eq!(
        ask("sum(rate(requests[30s]))", "60"),
        json!({"resultType": "matrix", "result": [
            {"metric": {}, "values": [[1_700_000_040, "0.5"], [1_700_000_100, "0.5"]]},
        ]})
    );
    // A number is a series without labels here.
    assert_eq!(
        ask("time()", "45.5"),
        json!({"resultType": "matrix", "result": [
            {"metric": {}, "values": [[1_700_000_040, "1700000040"], [1_700_000_085.5, "1700000085.5"]]},
        ]})
    );
    assert_eq!(
        ask("other", "60"),
        json!({"resultType": "matrix", "result": []})
    );
}

#[test]
fn several_selectors_are_found_in_every_way() {
    let nova = Nova::new();
    nova.write(r#"used{host="a"}"#, &[(1, 30.0)]);
    nova.write(r#"used{host="b"}"#, &[(1, 10.0)]);
    nova.write(r#"total{host="a"}"#, &[(1, 60.0)]);
    nova.write(r#"total{host="b",rack="1"}"#, &[(1, 40.0)]);
    let found = |query: &str| {
        let result = nova.now(query);
        let values = result.as_array().unwrap().iter();
        let values = values.map(|series| series["value"][1].as_str().unwrap().to_owned());
        values.collect::<Vec<_>>()
    };
    for (query, expected) in [
        ("used / on (host) total", &["0.5", "0.25"][..]),
        ("used / total", &["0.5"]),
        ("{host=\"a\"}", &["60", "30"]),
        ("{__name__=~\".*a.*\"}", &["60", "40"]),
        ("{__name__=~\"used|total\", host=~\"b|c\"}", &["40", "10"]),
        ("{__name__!=\"\"}", &["60", "40", "30", "10"]),
        ("{__name__=~\".+\", host!~\"a|c\"}", &["40", "10"]),
        ("total{rack=\"\"}", &["60"]),
        ("total{rack=~\"|1\"}", &["60", "40"]),
        ("total{rack!=\"\"}", &["40"]),
        ("total{rack=~\"1|2\"}", &["40"]),
        ("total{rack!~\".*\", host=\"a\"}", &[]),
        ("sum({host=~\".+\"})", &["140"]),
        ("used - used", &["0", "0"]),
    ] {
        assert_eq!(found(query), expected, "{query}");
    }
}

#[test]
fn a_stale_marker_ends_a_series() {
    let nova = Nova::new();
    nova.write("up", &[(60, 1.0), (30, f64::from_bits(STALE_MARKER))]);
    assert_eq!(nova.now("up"), json!([]));
    let counted = nova.now("count_over_time(up[5m])");
    assert_eq!(counted[0]["value"][1], "1");
}

/// The same answers come from memory, from disk, and from both.
#[test]
fn it_does_not_matter_where_points_are() {
    let in_memory = Nova::new();
    let on_disk = Nova::with_segments(7);
    for nova in [&in_memory, &on_disk] {
        for batch in 0..40_i64 {
            let values = |host: i64| {
                let value = f64::from(u8::try_from(batch * (host + 3) * 37 % 101).unwrap()) / 7.0;
                [
                    (600 - batch * 15 + host, value),
                    (600 - batch * 15 - 3, value + 1.0),
                ]
            };
            for host in 0..3 {
                nova.write(&format!("load{{host=\"{host}\"}}"), &values(host));
            }
        }
    }
    for query in [
        "load",
        "rate(load[2m])",
        "sum by (host) (increase(load[1m]))",
        "max_over_time(load[90s]) - min_over_time(load[90s])",
        "quantile_over_time(0.3, load[3m])",
        "avg(load offset 1m) * 2 > 5",
    ] {
        let parameters = [
            ("query", query),
            ("start", "1699999500"),
            ("end", "1700000100"),
            ("step", "20"),
        ];
        let ask = |nova: &Nova| nova.data("/api/v1/query_range", &parameters);
        let expected = ask(&in_memory);
        assert!(!expected["result"].as_array().unwrap().is_empty());
        assert_eq!(ask(&on_disk), expected, "{query}");
    }
}

#[test]
fn malformed_requests_are_refused() {
    let nova = Nova::new();
    let range = |start, end, step| {
        [
            ("query", "1"),
            ("start", start),
            ("end", end),
            ("step", step),
        ]
    };
    for (path, parameters, expected) in [
        ("query", &[][..], "at 1:1: the query is empty"),
        (
            "query",
            &[("query", "rat(cpu[5m])")],
            "at 1:1: unknown function",
        ),
        ("query", &[("query", "cpu[5m]")], "the result is a window"),
        (
            "query",
            &[("query", "1"), ("time", "now")],
            "the parameter time isn't a time: \"now\"",
        ),
        (
            "query",
            &[("query", "1"), ("limit", "-1")],
            "the parameter limit isn't a number",
        ),
        (
            "query",
            &[("query", "1"), ("timeout", "0s")],
            "at least one millisecond",
        ),
        (
            "query",
            &[("query", "1"), ("lookback_delta", "x")],
            "isn't a duration",
        ),
        (
            "query_range",
            &range("", "2", "1"),
            "the parameter start is missing",
        ),
        (
            "query_range",
            &range("1", "2", ""),
            "the parameter step is missing",
        ),
        (
            "query_range",
            &range("1", "2", "0"),
            "at least one millisecond",
        ),
        (
            "query_range",
            &range("2", "1", "1"),
            "the end is before the start",
        ),
        ("query_range", &range("0", "11001", "1"), "11000"),
        (
            "labels",
            &[("start", "2"), ("end", "1")],
            "the end is before the start",
        ),
        (
            "labels",
            &[("match[]", "cpu offset 5m")],
            "can't have an offset",
        ),
        ("labels", &[("match[]", "{host=~\".*\"}")], "at 1:1"),
        ("series", &[], "match[] is missing"),
        ("series", &[("match[]", "cpu + 1")], "has to select series"),
        ("series", &[("match[]", "cpu[5m]")], "has to select series"),
    ] {
        let (status, kind, text) = nova.refusal(&format!("/api/v1/{path}"), parameters);
        assert_eq!((status, kind.as_str()), (400, "bad_data"), "{text}");
        assert!(text.contains(expected), "{text} for {parameters:?}");
    }
    let long = format!("1{}", " ".repeat(4096));
    let (status, _, text) = nova.refusal("/api/v1/query", &[("query", &long)]);
    assert_eq!(status, 400, "{text}");
    // Others add parameters that only they know.
    nova.data(
        "/api/v1/query",
        &[("query", "1"), ("stats", "all"), ("query", "x y")],
    );
}

#[test]
fn what_is_missing_can_be_counted() {
    let nova = Nova::new();
    let parameters = [("query".to_owned(), "topk(3, cpu)".to_owned())];
    let request = Request::read(Endpoint::Query, &parameters, NOW).unwrap();
    let failure = request.answer(&Context {
        engine: &nova.engine,
        limits: &nova.limits,
        cancellation: &Cancellation::new(),
        max_text_bytes: 4096,
        metrics: None,
    });
    let failure = failure.unwrap_err();
    assert_eq!((failure.status, failure.unsupported), (400, Some("topk")));
    assert!(failure.message.contains("topk isn't supported by Nova"));
}

#[test]
fn limits_and_unclear_queries_have_their_own_status() {
    let mut nova = Nova::new();
    for host in 0..20 {
        let points: Vec<_> = (0..50).map(|age| (age, 1.0)).collect();
        nova.write(&format!("a{{host=\"{host}\"}}"), &points);
        nova.write(&format!("b{{host=\"{host}\"}}"), &points);
    }
    let refused = |nova: &Nova, query: &str, start: &str| {
        let parameters = [
            ("query", query),
            ("start", start),
            ("end", "1700000100"),
            ("step", "1"),
        ];
        nova.refusal("/api/v1/query_range", &parameters)
    };
    for (query, expected) in [
        ("rate({__name__=~\"a|b\"}[10s])", "have the same labels"),
        ("a + on () b", "several series"),
    ] {
        let (status, kind, text) = refused(&nova, query, "1700000090");
        assert_eq!((status, kind.as_str()), (422, "execution"), "{text}");
        assert!(text.contains(expected), "{text}");
    }
    let usual = nova.limits;
    for (limits, code) in [
        (
            Limits {
                max_series: 39,
                ..usual
            },
            "SERIES_LIMIT",
        ),
        (
            Limits {
                max_points_scanned: 100,
                ..usual
            },
            "SCAN_LIMIT",
        ),
        (
            Limits {
                max_result_points: 219,
                ..usual
            },
            "RESULT_LIMIT",
        ),
        (
            Limits {
                max_memory_bytes: 1000,
                ..usual
            },
            "MEMORY_LIMIT",
        ),
    ] {
        nova.limits = limits;
        let (status, kind, text) = refused(&nova, "a + b", "1700000090");
        assert_eq!((status, kind.as_str()), (422, "execution"), "{text}");
        assert!(text.starts_with(&format!("{code} ")), "{text}");
    }
    nova.limits = Limits {
        timeout: Duration::ZERO,
        ..usual
    };
    let (status, kind, text) = refused(&nova, "a + b", "1700000090");
    assert_eq!((status, kind.as_str()), (503, "timeout"), "{text}");
    assert!(text.starts_with("DEADLINE_EXCEEDED "), "{text}");
}

/// Databases from before the rule can have such a series.
#[test]
fn a_label_with_the_name_of_the_metric_is_refused() {
    // Writes refuse such a series, so only a database from before that can have one, here in its log.
    let directory = tempdir().unwrap();
    let mut log = Wal::create(directory.path().join("nova.wal")).unwrap();
    let old: SeriesKey = r#"cpu{__name__="x"}"#.parse().unwrap();
    log.append(&old, &Point::new(NOW - 1000, 1.0)).unwrap();
    drop(log);
    let nova = Nova::open(directory, 1_000_000);
    nova.write("cpu", &[(1, 1.0)]);
    let (status, _, text) = nova.refusal("/api/v1/query", &[("query", "cpu")]);
    assert_eq!(status, 422);
    assert!(text.contains(r#"cpu{__name__="x"}"#), "{text}");
}

#[test]
fn names_and_values_are_listed() {
    let nova = Nova::new();
    nova.write(r#"cpu{host="b",region="eu"}"#, &[(1, 1.0)]);
    nova.write(r#"cpu{host="a"}"#, &[(1, 1.0)]);
    nova.write(r#"disk{host="c",rack="1"}"#, &[(1, 1.0)]);
    let list =
        |path: &str, parameters: &[(&str, &str)]| nova.data(&format!("/api/v1/{path}"), parameters);
    let hosts = "label/host/values";
    for (path, matches, expected) in [
        (
            "labels",
            &[][..],
            json!(["__name__", "host", "rack", "region"]),
        ),
        ("labels", &["cpu"], json!(["__name__", "host", "region"])),
        ("labels", &["other"], json!([])),
        (hosts, &[], json!(["a", "b", "c"])),
        (hosts, &["cpu"], json!(["a", "b"])),
        (
            hosts,
            &["cpu{region=\"\"}", "{rack=~\".+\"}"],
            json!(["a", "c"]),
        ),
        ("label/__name__/values", &[], json!(["cpu", "disk"])),
        ("label/__name__/values", &["{rack=\"1\"}"], json!(["disk"])),
        ("label/other/values", &[], json!([])),
        (
            "series",
            &["{host=~\"a|c\"}", "disk"],
            json!([{"__name__": "cpu", "host": "a"}, {"__name__": "disk", "host": "c", "rack": "1"}]),
        ),
    ] {
        let parameters: Vec<_> = matches.iter().map(|text| ("match[]", *text)).collect();
        assert_eq!(list(path, &parameters), expected, "{path} {matches:?}");
    }
    // They can be wrong, but have no effect.
    let long_ago = [("start", "1"), ("end", "2"), ("match[]", "cpu")];
    assert_eq!(list(hosts, &long_ago), json!(["a", "b"]));
}

#[test]
fn lists_and_answers_say_if_something_is_missing() {
    let mut nova = Nova::new();
    for host in 0..5 {
        nova.write(&format!("cpu{{host=\"{host}\"}}"), &[(1, 1.0)]);
    }
    let query = [("query", "cpu")];
    let count = |nova: &Nova, path: &str, parameters: &[(&str, &str)]| {
        let answer = nova.ask(&format!("/api/v1/{path}"), parameters).unwrap();
        let data = &answer["data"];
        let list = data.get("result").unwrap_or(data).as_array().unwrap().len();
        let warnings = answer.get("warnings");
        if let Some(warnings) = warnings {
            assert_eq!(*warnings, json!(["results truncated due to limit"]));
        }
        (list, warnings.is_some())
    };
    let cases = |nova: &Nova, limit: &str| {
        [
            ("query", &query[..]),
            ("series", &[("match[]", "cpu")]),
            ("label/host/values", &[]),
            ("label/host/values", &[("match[]", "cpu")]),
        ]
        .map(|(path, parameters)| {
            let parameters = [parameters, &[("limit", limit)]].concat();
            count(nova, path, &parameters)
        })
    };
    assert_eq!(cases(&nova, "4"), [(4, true); 4]);
    assert_eq!(cases(&nova, "5"), [(5, false); 4]);
    assert_eq!(cases(&nova, "0"), [(5, false); 4]);
    assert_eq!(cases(&nova, ""), [(5, false); 4]);
    assert_eq!(count(&nova, "labels", &[("limit", "1")]), (1, true));
    assert_eq!(count(&nova, "labels", &[("limit", "2")]), (2, false));
    // Nobody gets more names than a query can have series, whatever they ask for. A query for more of them fails.
    nova.limits.max_series = 3;
    for (path, parameters) in [
        ("series", &[("match[]", "cpu")][..]),
        ("label/host/values", &[]),
        ("label/host/values", &[("match[]", "cpu")]),
    ] {
        let parameters = [parameters, &[("limit", "4")]].concat();
        assert_eq!(count(&nova, path, &parameters), (3, true), "{path}");
    }
    let (status, _, text) = nova.refusal("/api/v1/query", &[("query", "cpu"), ("limit", "4")]);
    assert_eq!(status, 422, "{text}");
}

#[test]
fn answers_say_which_points_they_lack() {
    let nova = Nova::with_segments(10);
    let points: Vec<_> = (0..10).map(|age| (age, 1.0)).collect();
    nova.write("cpu", &points);
    nova.write("mem", &[(1, 2.0)]);
    while nova.engine.disk_segment_count() == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let files = std::fs::read_dir(nova.directory.path().join("segments")).unwrap();
    let path = files
        .map(|file| file.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .unwrap();
    let segment = Segment::open(&path).unwrap();
    let block = segment
        .series()
        .next()
        .unwrap()
        .blocks(i64::MIN, i64::MAX)
        .next()
        .unwrap();
    let position = usize::try_from(block.file_range().start).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[position] ^= 1;
    std::fs::write(&path, bytes).unwrap();

    let answer = nova
        .ask("/api/v1/query", &[("query", "count_over_time(cpu[1m])")])
        .unwrap();
    assert_eq!(answer["data"]["result"], json!([]), "{answer}");
    let warning = "points of cpu from 1700000091 to 1700000100 can't be read, so values that need them are missing or \
                   wrong";
    assert_eq!(answer["warnings"], json!([warning]));
    // Other series are whole.
    assert_eq!(
        nova.now("mem"),
        json!([{"metric": {"__name__": "mem"}, "value": [1_700_000_100, "2"]}])
    );
}

/// A user that may only use some metrics gets the same answers as from a database without the others, refusals
/// included.
#[test]
fn a_user_with_some_metrics_sees_a_database_of_those_only() {
    let all = Nova::new();
    let theirs = Nova::new();
    let series = [
        (r#"team_cpu{a="b",job="x"}"#, true),
        (r#"team_cpu{a="c",job="x"}"#, true),
        (r#"team_mem{a="b"}"#, true),
        (r#"other_cpu{a="b",secret="s"}"#, false),
        (r#"other_mem{secret="t",job="y"}"#, false),
        (r#"xteam_cpu{a="b"}"#, false),
    ];
    for ((series, is_theirs), number) in series.into_iter().zip(1_u8..) {
        let number = f64::from(number);
        let points = [(300, 1.0), (120, number), (60, 2.0 * number)];
        all.write(series, &points);
        if is_theirs {
            theirs.write(series, &points);
        }
    }
    let metrics: Metrics<'_> = &|metric: &str| metric.starts_with("team_");
    let queries = [
        "team_cpu",
        "other_cpu",
        r#"{a="b"}"#,
        r#"{a=~"b|c"}"#,
        r#"{__name__=~".*cpu"}"#,
        r#"{__name__=~"team_.*|other_.*", a!=""}"#,
        r#"{job!="x", a=~".+"}"#,
        r#"count({a=~".+"})"#,
        r#"count by (__name__) ({a=~".+"})"#,
        r#"sum by (secret) ({a="b"})"#,
        r#"topk(1, {a="b"})"#,
        r#"count({a="b"}) + count(team_mem)"#,
        r#"rate({a="b"}[5m])"#,
        r#"max_over_time({a=~".+"}[10m])"#,
        r#"{a="b"} * on(a) group_left team_mem"#,
        r#"count({secret=~".+"})"#,
    ];
    let end = (NOW / 1000).to_string();
    let mut asked = Vec::new();
    for query in queries {
        asked.push(("/api/v1/query", vec![("query", query)]));
        let range = [
            ("start", "1700000000"),
            ("end", end.as_str()),
            ("step", "30"),
        ];
        let mut range = range.to_vec();
        range.push(("query", query));
        asked.push(("/api/v1/query_range", range));
    }
    for listed in [
        "/api/v1/labels",
        "/api/v1/label/__name__/values",
        "/api/v1/label/a/values",
    ] {
        asked.push((listed, vec![]));
        asked.push((listed, vec![("match[]", r#"{a=~".+"}"#)]));
        asked.push((listed, vec![("match[]", "other_cpu")]));
    }
    for selector in [
        r#"{a="b"}"#,
        r#"{__name__=~".+"}"#,
        "other_mem",
        r#"{secret="s"}"#,
    ] {
        asked.push(("/api/v1/series", vec![("match[]", selector)]));
    }
    for (path, parameters) in asked {
        let limited = all.ask_for(path, &parameters, Some(metrics));
        let expected = theirs.ask(path, &parameters);
        assert_eq!(limited, expected, "{path} {parameters:?}");
        // An error may repeat the query, but an answer names only what is there.
        if let Ok(answer) = limited {
            let text = answer.to_string();
            assert!(
                !text.contains("other_") && !text.contains("\"s\""),
                "{text}"
            );
        }
    }
}

/// A segment is gone with the copy of its index, so nobody knows which series it had.
#[test]
fn answers_say_that_series_may_be_missing() {
    let nova = Nova::with_segments(4);
    nova.write("mem", &[(1, 1.0), (2, 1.0), (3, 1.0), (4, 1.0)]);
    while nova.engine.disk_segment_count() == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    nova.write("cpu", &[(1, 1.0)]);
    let Nova {
        engine, directory, ..
    } = nova;
    drop(engine);
    for file in std::fs::read_dir(directory.path().join("segments")).unwrap() {
        let path = file.unwrap().path();
        let extension = path.extension().and_then(|extension| extension.to_str());
        if matches!(extension, Some("seg" | "index")) {
            std::fs::remove_file(path).unwrap();
        }
    }
    let nova = Nova::open(directory, 4);

    let ask = |query: &str| nova.ask("/api/v1/query", &[("query", query)]).unwrap();
    // The same series twice is one warning.
    let answer = ask("count_over_time(mem[10s]) / count_over_time(mem[10s])");
    assert_eq!(answer["data"]["result"], json!([]), "{answer}");
    let warnings = answer["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{answer}");
    let named = warnings[0].as_str().unwrap();
    assert!(named.starts_with("points of mem from "), "{named}");
    let unnamed = "a segment can't be read, so series that only it has are missing, and nothing says which ones they are";
    let answer = ask(r#"{__name__=~"m.*"}"#);
    assert_eq!(answer["data"]["result"], json!([]), "{answer}");
    assert_eq!(answer["warnings"], json!([unnamed]));
}

/// Only `QUERY` reads a rollup by its name. In `PromQL`, that finds nothing, as in Prometheus, and a warning says where
/// the values are.
#[test]
fn the_name_of_a_rollup_leads_to_its_series() {
    let nova = Nova::new();
    nova.write("cpu", &[(1, 1.0)]);
    let rollup = Rollup {
        name: "cpu:1m".to_owned(),
        selector: "cpu".parse().unwrap(),
        width_ms: 60_000,
        functions: RollupFunctions::MIN.with(RollupFunctions::MAX),
        retention: Retention::FOREVER,
        output: RollupOutput::Named,
    };
    nova.engine.set_rollup(rollup).unwrap();
    let warning = "cpu:1m is a rollup, which PromQL can't read by its name. Its values are in cpu:1m:min, cpu:1m:max";
    for (path, times) in [
        ("/api/v1/query", &[][..]),
        (
            "/api/v1/query_range",
            &[
                ("start", "1700000000"),
                ("end", "1700000100"),
                ("step", "50"),
            ],
        ),
    ] {
        let ask = |query: &str| {
            let parameters = [&[("query", query)], times].concat();
            nova.ask(path, &parameters).unwrap()
        };
        // The result is as in Prometheus, and the same name twice is one warning.
        for query in ["cpu:1m", "max(cpu:1m) + sum(cpu:1m)"] {
            let answer = ask(query);
            assert_eq!(answer["data"]["result"], json!([]), "{query}");
            assert_eq!(answer["warnings"], json!([warning]), "{query}");
        }
        for other in ["cpu", "cpu:1m:max", "cpu:2m", r#"{__name__=~"cpu.*"}"#] {
            assert!(ask(other).get("warnings").is_none(), "{other}");
        }
    }
}
