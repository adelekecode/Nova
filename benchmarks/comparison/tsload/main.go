// tsload writes the same points into Nova, VictoriaMetrics, QuestDB, or TimescaleDB, each through the way its
// documentation recommends for many points, and then times the same range reads in each. Every answer that is checked
// is compared with what this program computes from the data.
//
//	tsload load  -target nova -url http://127.0.0.1:7424 -clients 8 -json load.json
//	tsload check -target nova -url http://127.0.0.1:7424
//	tsload query -target nova -url http://127.0.0.1:7424 -kind raw -clients 1 -json raw.json
//
// http_compare.py starts the databases and runs these in turn.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"math"
	"math/rand"
	"net/http"
	"net/url"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

// The data: series `cpu{host="h0000"..,region="r0".."r9"}`, one point every Interval for one day, from Start.
var (
	Start    = time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC).UnixMilli()
	Interval = int64(10_000)
	Hour     = int64(3_600_000)
	Regions  = 10
)

type config struct {
	target, url, kind, out string
	series, steps, batch   int
	clients, queries       int
	warmup                 int
	seed                   int64
}

func host(i int) string   { return fmt.Sprintf("h%04d", i) }
func region(i int) string { return fmt.Sprintf("r%d", i%Regions) }

// Each series is a random walk between 0 and 100 with two decimals, like a processor's load, from a generator that
// gives the same numbers everywhere. Simpler data, such as a counter, would let some databases compress it to almost
// nothing, which real data doesn't allow.
var (
	walks   [][]float64
	walksMu sync.Mutex
)

func walk(i, steps int) []float64 {
	state := uint64(i)*0x9E3779B97F4A7C15 + 1
	next := func() uint64 { // splitmix64
		state += 0x9E3779B97F4A7C15
		z := state
		z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9
		z = (z ^ (z >> 27)) * 0x94D049BB133111EB
		return z ^ (z >> 31)
	}
	v := float64(10 + i%70)
	out := make([]float64, steps)
	for k := range out {
		v += (float64(next()%301) - 150) / 100 // -1.50 .. +1.50
		v = math.Min(100, math.Max(0, math.Round(v*100)/100))
		out[k] = v
	}
	return out
}

// value is the same in every database, and its averages can be computed exactly here.
func value(i, k int) float64 {
	walksMu.Lock()
	defer walksMu.Unlock()
	if walks == nil {
		walks = make([][]float64, 1<<16)
	}
	if walks[i] == nil {
		walks[i] = walk(i, maxSteps)
	}
	return walks[i][k]
}

var maxSteps = 8640

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: tsload load|check|query [flags]")
		os.Exit(2)
	}
	cmd := os.Args[1]
	fs := flag.NewFlagSet(cmd, flag.ExitOnError)
	var c config
	fs.StringVar(&c.target, "target", "nova", "nova, victoriametrics, questdb, or timescaledb")
	fs.StringVar(&c.url, "url", "", "HTTP address, or a Postgres connection string for timescaledb")
	fs.StringVar(&c.kind, "kind", "raw", "query: raw (one series, one hour, every point), avg (one series, one day, hourly averages), region (100 series of one region, one day, hourly averages)")
	fs.StringVar(&c.out, "json", "", "file for the results")
	fs.IntVar(&c.series, "series", 1000, "number of series")
	fs.IntVar(&c.steps, "steps", 8640, "points of each series, one every 10 seconds")
	fs.IntVar(&c.batch, "batch", 1000, "points in each write request; must divide series")
	fs.IntVar(&c.clients, "clients", 8, "clients at once")
	fs.IntVar(&c.queries, "queries", 500, "queries timed")
	fs.IntVar(&c.warmup, "warmup", 50, "queries before timing starts")
	fs.Int64Var(&c.seed, "seed", 1, "seed for the series and hours that queries pick")
	_ = fs.Parse(os.Args[2:])
	maxSteps = c.steps
	if c.series%c.batch != 0 {
		fail("-batch must divide -series")
	}

	var result map[string]any
	var err error
	switch cmd {
	case "load":
		result, err = load(c)
	case "check":
		result, err = check(c)
	case "query":
		result, err = query(c)
	default:
		err = fmt.Errorf("unknown command %q", cmd)
	}
	if err != nil {
		fail(err.Error())
	}
	result["target"], result["command"] = c.target, cmd
	text, _ := json.MarshalIndent(result, "", "  ")
	if c.out != "" {
		if err := os.WriteFile(c.out, append(text, '\n'), 0o644); err != nil {
			fail(err.Error())
		}
	}
	fmt.Println(string(text))
}

func fail(message string) {
	fmt.Fprintln(os.Stderr, "tsload:", message)
	os.Exit(1)
}

// ---------------------------------------------------------------- writing

// body renders request number b: points b*batch .. (b+1)*batch-1, ordered by time first, then by series. So all
// requests together send every series at one time before the next time, as collectors do.
func body(target string, c config, b int) []byte {
	var buf bytes.Buffer
	buf.Grow(c.batch * 64)
	perStep := c.series / c.batch
	k, first := b/perStep, (b%perStep)*c.batch
	ts := Start + int64(k)*Interval
	tsText := strconv.FormatInt(ts, 10)
	pgTime := time.UnixMilli(ts).UTC().Format("2006-01-02 15:04:05+00")
	for i := first; i < first+c.batch; i++ {
		v := strconv.FormatFloat(value(i, k), 'f', -1, 64)
		switch target {
		case "nova":
			fmt.Fprintf(&buf, "cpu{host=\"%s\",region=\"%s\"} %s %s\n", host(i), region(i), tsText, v)
		case "victoriametrics":
			fmt.Fprintf(&buf, "cpu{host=\"%s\",region=\"%s\"} %s %s\n", host(i), region(i), v, tsText)
		case "questdb":
			fmt.Fprintf(&buf, "cpu,host=%s,region=%s value=%s %s\n", host(i), region(i), v, tsText)
		case "timescaledb":
			fmt.Fprintf(&buf, "%s\t%s\t%s\t%s\n", pgTime, host(i), region(i), v)
		}
	}
	return buf.Bytes()
}

type writer interface {
	write(ctx context.Context, body []byte) error
}

type httpWriter struct {
	client *http.Client
	url    string
}

func (w httpWriter) write(ctx context.Context, body []byte) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, w.url, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "text/plain")
	resp, err := w.client.Do(req)
	if err != nil {
		return err
	}
	answer, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode/100 != 2 {
		return fmt.Errorf("%s: %s", resp.Status, strings.TrimSpace(string(answer)))
	}
	return nil
}

type pgWriter struct{ pool *pgxpool.Pool }

func (w pgWriter) write(ctx context.Context, body []byte) error {
	conn, err := w.pool.Acquire(ctx)
	if err != nil {
		return err
	}
	defer conn.Release()
	_, err = conn.Conn().PgConn().CopyFrom(ctx, bytes.NewReader(body), "COPY cpu (ts, host, region, value) FROM STDIN")
	return err
}

func httpClient(clients int) *http.Client {
	return &http.Client{Timeout: 5 * time.Minute, Transport: &http.Transport{
		Proxy: nil, MaxIdleConns: clients * 2, MaxIdleConnsPerHost: clients * 2, DisableCompression: true,
	}}
}

func newWriter(c config) (writer, func(), error) {
	switch c.target {
	case "nova":
		return httpWriter{httpClient(c.clients), c.url + "/v1/write"}, func() {}, nil
	case "victoriametrics":
		return httpWriter{httpClient(c.clients), c.url + "/api/v1/import/prometheus"}, func() {}, nil
	case "questdb":
		return httpWriter{httpClient(c.clients), c.url + "/write?precision=ms"}, func() {}, nil
	case "timescaledb":
		cfg, err := pgxpool.ParseConfig(c.url)
		if err != nil {
			return nil, nil, err
		}
		cfg.MaxConns = int32(c.clients)
		pool, err := pgxpool.NewWithConfig(context.Background(), cfg)
		if err != nil {
			return nil, nil, err
		}
		return pgWriter{pool}, pool.Close, nil
	}
	return nil, nil, fmt.Errorf("unknown target %q", c.target)
}

func load(c config) (map[string]any, error) {
	w, closeWriter, err := newWriter(c)
	if err != nil {
		return nil, err
	}
	defer closeWriter()
	requests := c.series * c.steps / c.batch
	// Every request is rendered before the clock starts, so the clients spend their time sending.
	bodies := make([][]byte, requests)
	var bytesSent int64
	for b := range bodies {
		bodies[b] = body(c.target, c, b)
		bytesSent += int64(len(bodies[b]))
	}
	ctx := context.Background()
	var next atomic.Int64
	waits := make([][]time.Duration, c.clients)
	errs := make([]error, c.clients)
	cpuBefore := ownCPU()
	began := time.Now()
	var wg sync.WaitGroup
	for client := range c.clients {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				b := int(next.Add(1) - 1)
				if b >= requests {
					return
				}
				sent := time.Now()
				if err := w.write(ctx, bodies[b]); err != nil {
					errs[client] = fmt.Errorf("request %d: %w", b, err)
					next.Store(int64(requests))
					return
				}
				waits[client] = append(waits[client], time.Since(sent))
			}
		}()
	}
	wg.Wait()
	elapsed := time.Since(began)
	for _, err := range errs {
		if err != nil {
			return nil, err
		}
	}
	all := merge(waits)
	points := c.series * c.steps
	return map[string]any{
		"points": points, "requests": requests, "batch": c.batch, "clients": c.clients, "bytes": bytesSent,
		"seconds":            elapsed.Seconds(),
		"points_per_second":  float64(points) / elapsed.Seconds(),
		"request_ms":         percentiles(all),
		"client_cpu_seconds": ownCPU() - cpuBefore,
	}, nil
}

// ---------------------------------------------------------------- reading

type point struct {
	ts int64
	v  float64
}

// answer maps a host to its points, or to hourly averages stamped with the start of each hour.
type answer map[string][]point

type reader interface {
	run(ctx context.Context, kind string, arg int, hour int) (answer, error)
	close()
}

// What the queries choose: a series and an hour for raw, a series for avg, a region for region.
func choices(c config, count int) [][2]int {
	rng := rand.New(rand.NewSource(c.seed))
	hours := c.steps * int(Interval) / int(Hour)
	out := make([][2]int, count)
	for i := range out {
		switch c.kind {
		case "region":
			out[i] = [2]int{rng.Intn(Regions), 0}
		default:
			out[i] = [2]int{rng.Intn(c.series), rng.Intn(hours)}
		}
	}
	return out
}

func expected(c config, kind string, arg, hour int) answer {
	perHour := int(Hour / Interval)
	hours := c.steps / perHour
	want := answer{}
	averages := func(i int) []point {
		var out []point
		for h := range hours {
			sum := 0.0
			for k := h * perHour; k < (h+1)*perHour; k++ {
				sum += value(i, k)
			}
			out = append(out, point{Start + int64(h)*Hour, sum / float64(perHour)})
		}
		return out
	}
	switch kind {
	case "raw":
		var pts []point
		for k := hour * perHour; k < (hour+1)*perHour; k++ {
			pts = append(pts, point{Start + int64(k)*Interval, value(arg, k)})
		}
		want[host(arg)] = pts
	case "avg":
		want[host(arg)] = averages(arg)
	case "region":
		for i := arg; i < c.series; i += Regions {
			want[host(i)] = averages(i)
		}
	}
	return want
}

func compare(got, want answer) error {
	if len(got) != len(want) {
		return fmt.Errorf("%d series, expected %d", len(got), len(want))
	}
	for h, pts := range want {
		g := got[h]
		sort.Slice(g, func(a, b int) bool { return g[a].ts < g[b].ts })
		if len(g) != len(pts) {
			return fmt.Errorf("%s: %d values, expected %d", h, len(g), len(pts))
		}
		for i := range pts {
			if g[i].ts != pts[i].ts {
				return fmt.Errorf("%s: time %d, expected %d", h, g[i].ts, pts[i].ts)
			}
			if math.Abs(g[i].v-pts[i].v) > 1e-9*math.Max(1, math.Abs(pts[i].v)) {
				return fmt.Errorf("%s at %d: %v, expected %v", h, pts[i].ts, g[i].v, pts[i].v)
			}
		}
	}
	return nil
}

func check(c config) (map[string]any, error) {
	r, err := newReader(c)
	if err != nil {
		return nil, err
	}
	defer r.close()
	checked := map[string]int{}
	for _, kind := range []string{"raw", "avg", "region"} {
		c.kind = kind
		n := 20
		if kind == "region" {
			n = Regions
		}
		for i, choice := range choices(c, n) {
			if kind == "region" {
				choice[0] = i
			}
			got, err := r.run(context.Background(), kind, choice[0], choice[1])
			if err != nil {
				return nil, fmt.Errorf("%s: %w", kind, err)
			}
			if err := compare(got, expected(c, kind, choice[0], choice[1])); err != nil {
				return nil, fmt.Errorf("%s query for %v answered wrong: %w", kind, choice, err)
			}
			checked[kind]++
		}
	}
	return map[string]any{"checked": checked, "ok": true}, nil
}

func query(c config) (map[string]any, error) {
	r, err := newReader(c)
	if err != nil {
		return nil, err
	}
	defer r.close()
	ctx := context.Background()
	all := choices(c, c.warmup+c.queries)
	for _, choice := range all[:c.warmup] {
		if _, err := r.run(ctx, c.kind, choice[0], choice[1]); err != nil {
			return nil, err
		}
	}
	work := all[c.warmup:]
	var next atomic.Int64
	waits := make([][]time.Duration, c.clients)
	errs := make([]error, c.clients)
	began := time.Now()
	var wg sync.WaitGroup
	for client := range c.clients {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				q := int(next.Add(1) - 1)
				if q >= len(work) {
					return
				}
				sent := time.Now()
				if _, err := r.run(ctx, c.kind, work[q][0], work[q][1]); err != nil {
					errs[client] = err
					next.Store(int64(len(work)))
					return
				}
				waits[client] = append(waits[client], time.Since(sent))
			}
		}()
	}
	wg.Wait()
	elapsed := time.Since(began)
	for _, err := range errs {
		if err != nil {
			return nil, err
		}
	}
	return map[string]any{
		"kind": c.kind, "clients": c.clients, "queries": len(work), "seconds": elapsed.Seconds(),
		"queries_per_second": float64(len(work)) / elapsed.Seconds(),
		"ms":                 percentiles(merge(waits)),
	}, nil
}

func newReader(c config) (reader, error) {
	switch c.target {
	case "nova":
		return &novaReader{httpClient(c.clients), c.url, c}, nil
	case "victoriametrics":
		return &vmReader{httpClient(c.clients), c.url, c}, nil
	case "questdb":
		return &questReader{httpClient(c.clients), c.url, c}, nil
	case "timescaledb":
		cfg, err := pgxpool.ParseConfig(c.url)
		if err != nil {
			return nil, err
		}
		cfg.MaxConns = int32(c.clients)
		pool, err := pgxpool.NewWithConfig(context.Background(), cfg)
		if err != nil {
			return nil, err
		}
		return &pgReader{pool, c}, nil
	}
	return nil, fmt.Errorf("unknown target %q", c.target)
}

// window gives the first and last millisecond that a query covers.
func window(c config, kind string, hour int) (int64, int64) {
	if kind == "raw" {
		from := Start + int64(hour)*Hour
		return from, from + Hour - 1
	}
	return Start, Start + int64(c.steps)*Interval - 1
}

func get(ctx context.Context, client *http.Client, address string) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, address, nil)
	if err != nil {
		return nil, err
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode/100 != 2 {
		return nil, fmt.Errorf("%s: %s", resp.Status, strings.TrimSpace(string(data)))
	}
	return data, nil
}

func selector(kind string, arg int) string {
	if kind == "region" {
		return fmt.Sprintf(`cpu{region="%s"}`, region(arg))
	}
	return fmt.Sprintf(`cpu{host="%s"}`, host(arg))
}

// Nova: its HTTP query, the same language as QUERY. Ranges include both ends.
type novaReader struct {
	client *http.Client
	url    string
	c      config
}

func (r *novaReader) close() {}

func (r *novaReader) run(ctx context.Context, kind string, arg, hour int) (answer, error) {
	from, to := window(r.c, kind, hour)
	q := fmt.Sprintf("%s %d %d", selector(kind, arg), from, to)
	if kind != "raw" {
		q += fmt.Sprintf(" AVG EVERY %d", Hour)
	}
	data, err := get(ctx, r.client, r.url+"/v1/query?q="+url.QueryEscape(q))
	if err != nil {
		return nil, err
	}
	var parsed struct {
		Series []struct {
			Labels json.RawMessage `json:"labels"`
			Points [][2]float64    `json:"points"`
		} `json:"series"`
	}
	if err := json.Unmarshal(data, &parsed); err != nil {
		return nil, err
	}
	out := answer{}
	for _, s := range parsed.Series {
		h := labelValue(s.Labels, "host")
		for _, p := range s.Points {
			out[h] = append(out[h], point{int64(p[0]), p[1]})
		}
	}
	return out, nil
}

// labelValue reads a label from {"a": "b"} or [["a", "b"]].
func labelValue(raw json.RawMessage, name string) string {
	var asMap map[string]string
	if json.Unmarshal(raw, &asMap) == nil {
		return asMap[name]
	}
	var asList [][2]string
	if json.Unmarshal(raw, &asList) == nil {
		for _, pair := range asList {
			if pair[0] == name {
				return pair[1]
			}
		}
	}
	return ""
}

// VictoriaMetrics: /api/v1/export for every stored point, and avg_over_time over windows that end a millisecond before
// each hour, so that they hold the same points as the hourly buckets of the others. nocache=1 turns off its cache of
// results, since the others have none.
type vmReader struct {
	client *http.Client
	url    string
	c      config
}

func (r *vmReader) close() {}

func seconds(ms int64) string { return strconv.FormatFloat(float64(ms)/1000, 'f', 3, 64) }

func (r *vmReader) run(ctx context.Context, kind string, arg, hour int) (answer, error) {
	from, to := window(r.c, kind, hour)
	out := answer{}
	if kind == "raw" {
		params := url.Values{"match[]": {selector(kind, arg)}, "start": {seconds(from)}, "end": {seconds(to)}}
		data, err := get(ctx, r.client, r.url+"/api/v1/export?"+params.Encode())
		if err != nil {
			return nil, err
		}
		for _, line := range bytes.Split(bytes.TrimSpace(data), []byte("\n")) {
			if len(line) == 0 {
				continue
			}
			var row struct {
				Metric     map[string]string `json:"metric"`
				Values     []float64         `json:"values"`
				Timestamps []int64           `json:"timestamps"`
			}
			if err := json.Unmarshal(line, &row); err != nil {
				return nil, err
			}
			for i := range row.Values {
				out[row.Metric["host"]] = append(out[row.Metric["host"]], point{row.Timestamps[i], row.Values[i]})
			}
		}
		return out, nil
	}
	params := url.Values{
		"query": {fmt.Sprintf("avg_over_time(%s[1h])", selector(kind, arg))},
		"start": {seconds(from + Hour - 1)}, "end": {seconds(to)}, "step": {"3600"}, "nocache": {"1"},
	}
	data, err := get(ctx, r.client, r.url+"/api/v1/query_range?"+params.Encode())
	if err != nil {
		return nil, err
	}
	var parsed struct {
		Data struct {
			Result []struct {
				Metric map[string]string `json:"metric"`
				Values [][2]any          `json:"values"`
			} `json:"result"`
		} `json:"data"`
	}
	if err := json.Unmarshal(data, &parsed); err != nil {
		return nil, err
	}
	for _, s := range parsed.Data.Result {
		for _, p := range s.Values {
			t := int64(math.Round(p[0].(float64) * 1000))
			v, _ := strconv.ParseFloat(p[1].(string), 64)
			// The window ends a millisecond before the next hour; its bucket starts an hour earlier.
			out[s.Metric["host"]] = append(out[s.Metric["host"]], point{t + 1 - Hour, v})
		}
	}
	return out, nil
}

// QuestDB: SQL over /exec, with SAMPLE BY for hourly averages.
type questReader struct {
	client *http.Client
	url    string
	c      config
}

func (r *questReader) close() {}

func iso(ms int64) string { return time.UnixMilli(ms).UTC().Format("2006-01-02T15:04:05.000000Z") }

func (r *questReader) run(ctx context.Context, kind string, arg, hour int) (answer, error) {
	from, to := window(r.c, kind, hour)
	span := fmt.Sprintf("timestamp >= '%s' AND timestamp < '%s'", iso(from), iso(to+1))
	var sql string
	switch kind {
	case "raw":
		sql = fmt.Sprintf("SELECT host, timestamp, value FROM cpu WHERE host = '%s' AND %s", host(arg), span)
	case "avg":
		sql = fmt.Sprintf("SELECT host, timestamp, avg(value) FROM cpu WHERE host = '%s' AND %s SAMPLE BY 1h ALIGN TO CALENDAR", host(arg), span)
	case "region":
		sql = fmt.Sprintf("SELECT host, timestamp, avg(value) FROM cpu WHERE region = '%s' AND %s SAMPLE BY 1h ALIGN TO CALENDAR", region(arg), span)
	}
	data, err := get(ctx, r.client, r.url+"/exec?"+url.Values{"query": {sql}}.Encode())
	if err != nil {
		return nil, err
	}
	var parsed struct {
		Dataset [][3]any `json:"dataset"`
	}
	if err := json.Unmarshal(data, &parsed); err != nil {
		return nil, err
	}
	out := answer{}
	for _, row := range parsed.Dataset {
		t, err := time.Parse(time.RFC3339Nano, row[1].(string))
		if err != nil {
			return nil, err
		}
		out[row[0].(string)] = append(out[row[0].(string)], point{t.UnixMilli(), row[2].(float64)})
	}
	return out, nil
}

// TimescaleDB: SQL with time_bucket, over a pool of connections with prepared statements.
type pgReader struct {
	pool *pgxpool.Pool
	c    config
}

func (r *pgReader) close() { r.pool.Close() }

func (r *pgReader) run(ctx context.Context, kind string, arg, hour int) (answer, error) {
	from, to := window(r.c, kind, hour)
	f, t := time.UnixMilli(from).UTC(), time.UnixMilli(to+1).UTC()
	var rows pgx.Rows
	var err error
	switch kind {
	case "raw":
		rows, err = r.pool.Query(ctx, "SELECT host, ts, value FROM cpu WHERE host = $1 AND ts >= $2 AND ts < $3", host(arg), f, t)
	case "avg":
		rows, err = r.pool.Query(ctx, "SELECT host, time_bucket('1 hour', ts) AS b, avg(value) FROM cpu WHERE host = $1 AND ts >= $2 AND ts < $3 GROUP BY host, b", host(arg), f, t)
	case "region":
		rows, err = r.pool.Query(ctx, "SELECT host, time_bucket('1 hour', ts) AS b, avg(value) FROM cpu WHERE region = $1 AND ts >= $2 AND ts < $3 GROUP BY host, b", region(arg), f, t)
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := answer{}
	for rows.Next() {
		var h string
		var ts time.Time
		var v float64
		if err := rows.Scan(&h, &ts, &v); err != nil {
			return nil, err
		}
		out[h] = append(out[h], point{ts.UnixMilli(), v})
	}
	return out, rows.Err()
}

// ---------------------------------------------------------------- figures

func merge(parts [][]time.Duration) []time.Duration {
	var all []time.Duration
	for _, p := range parts {
		all = append(all, p...)
	}
	sort.Slice(all, func(a, b int) bool { return all[a] < all[b] })
	return all
}

func percentiles(sorted []time.Duration) map[string]float64 {
	at := func(p float64) float64 {
		if len(sorted) == 0 {
			return 0
		}
		i := int(math.Ceil(p*float64(len(sorted)))) - 1
		return float64(sorted[max(i, 0)].Microseconds()) / 1000
	}
	return map[string]float64{"p50": at(0.50), "p90": at(0.90), "p99": at(0.99), "max": at(1)}
}

func ownCPU() float64 {
	var usage syscall.Rusage
	_ = syscall.Getrusage(syscall.RUSAGE_SELF, &usage)
	return time.Duration(usage.Utime.Nano() + usage.Stime.Nano()).Seconds()
}
