# Nova from Go

Use [go-redis](https://github.com/redis/go-redis), the usual Redis client:

```bash
go get github.com/redis/go-redis/v9
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)). Its metrics begin
with `nova_example_`, so it changes no data of yours.

```go
package main

import (
	"context"
	"fmt"
	"log"
	"maps"
	"slices"
	"strings"
	"time"

	"github.com/redis/go-redis/v9"
)

func main() {
	ctx := context.Background()
	nova := redis.NewClient(&redis.Options{Addr: "localhost:7422"})
	defer nova.Close()

	// A series is a name with labels. Times are in milliseconds since 1970.
	kitchen := `nova_example_temperature{room="kitchen"}`
	cellar := `nova_example_temperature{room="cellar"}`
	minute := 60_000
	day := int(time.Now().Unix()) / 86_400 * 86_400_000 // Midnight today, in UTC.
	end := day + 60*minute - 1                          // The end of the first hour.

	// Write a point. The series doesn't have to exist.
	if err := nova.TSAdd(ctx, kitchen, day, 20).Err(); err != nil {
		log.Fatal(err)
	}

	// Write several points in one command.
	points := [][]any{{kitchen, day + minute, 21}, {kitchen, day + 2*minute, 25}, {cellar, day, 12}}
	if err := nova.TSMAdd(ctx, points).Err(); err != nil {
		log.Fatal(err)
	}

	// Write thousands of points in one pipeline.
	_, err := nova.Pipelined(ctx, func(pipeline redis.Pipeliner) error {
		for second := range 3600 {
			pipeline.TSAdd(ctx, "nova_example_clicks", day+second*1000, 2)
		}
		return nil
	})
	if err != nil {
		log.Fatal(err)
	}

	// Read a range, averages per hour, and sums per half an hour.
	read := func(name string, options *redis.TSRangeOptions) (values []float64) {
		points, err := nova.TSRangeWithArgs(ctx, name, day, end, options).Result()
		if err != nil {
			log.Fatal(err)
		}
		for _, point := range points {
			values = append(values, point.Value)
		}
		return values
	}
	fmt.Println("kitchen", read(kitchen, nil))
	fmt.Println("average", read(kitchen, &redis.TSRangeOptions{Aggregator: redis.Avg, BucketDuration: 60 * minute}))
	halfHours := &redis.TSRangeOptions{Aggregator: redis.Sum, BucketDuration: 30 * minute}
	fmt.Println("clicks", read("nova_example_clicks", halfHours))

	// Find series by label.
	found, err := nova.TSMGet(ctx, []string{"room=(kitchen,cellar)"}).Result()
	if err != nil {
		log.Fatal(err)
	}
	for _, name := range slices.Sorted(maps.Keys(found)) {
		newest := found[name][1].([]any) // The time and the value.
		fmt.Println("newest", name, newest[1])
	}

	// Use Nova's own commands. This one combines all rooms: SERIES 1 <metric> 1 <time> <value>, or SERIES 0.
	answer, err := nova.Do(ctx, "QUERY", "nova_example_temperature", day, end, "MAX", "COMBINED").Text()
	if err != nil {
		log.Fatal(err)
	}
	words := strings.Fields(answer)
	if words[1] == "1" {
		fmt.Println("warmest", words[5])
	}
	if slices.Contains(words, "INCOMPLETE") {
		fmt.Println("The server can't read some of the points.")
	}

	// Keep temperatures for 30 days.
	if err := nova.Do(ctx, "RETENTION", "SET", "nova_example_temperature", "30d").Err(); err != nil {
		log.Fatal(err)
	}

	// An error of the server is a redis.Error, and its text starts with a code.
	if err := nova.TSGet(ctx, `nova_example_temperature{room="attic"}`).Err(); err != nil {
		fmt.Println("error", err)
	}
}
```

It prints:

```text
kitchen [20 21 25]
average [22]
clicks [3600 3600]
newest nova_example_temperature{room="cellar"} 12
newest nova_example_temperature{room="kitchen"} 25
warmest 25
error ERR TSDB: the key does not exist
```

## Good to know

- **Use `Pipelined`, not `TxPipelined`.** Nova has no transactions.
- **With a password**, set `Password` in `redis.Options`, and `Username` for a [user](../../docs/OPERATIONS.md#users) of
  its own. [Encrypted connections](../../docs/OPERATIONS.md#encryption) have a port of their own: set `Addr` to it, and
  `TLSConfig: &tls.Config{}`. For a certificate that you [made
  yourself](../../docs/guides/network.md#2-make-a-certificate), read `cert.pem` with `os.ReadFile`, add it to a
  `pool := x509.NewCertPool()` with `pool.AppendCertsFromPEM(...)`, and use `&tls.Config{RootCAs: pool}`.
- **An error of `TSMAdd` doesn't mean that nothing was stored.** It is that of the first point that was refused, such as
  for a wrong name. The others are stored.
- **`QUERY` answers with one line of text**, here `SERIES 1 nova_example_temperature 1 <time> <value>`: how many series,
  and for each one its key, how many points, and their times and values. Without data it is `SERIES 0`. Points that the
  server can't read because of a damaged disk are named after `INCOMPLETE` at the end, so what comes before lacks them.
  Splitting at spaces only works while no label's value has one, so for queries `BY` a label, use [HTTP with
  JSON](../../docs/HTTP.md). [Queries](../../docs/COMMANDS.md#queries) has all of it.
- **Rights.** A [user](../../docs/OPERATIONS.md#users) needs `write` to write, `read` to read, and `admin` for
  `RETENTION SET` as above. `NOPERM` says that one is missing.
- **With [replicas](../README.md#replicas),** give the client an address that always leads to the primary. A replica
  answers writes with the error `READONLY`.
- **A point can be written again.** The same time and value change nothing, and another value replaces the old one, so
  let one program write each series. go-redis relies on this: when the connection is lost, it connects again and repeats
  the command, up to 3 times (`MaxRetries`). Afterwards you get the error, and can repeat it yourself.
- **Send the time with every point** if you want that. With `"*"`, the server takes its present time, so writing
  again can add a second point.
- `TSMGet` and `TSMRange` give the answer as it arrives. With `Protocol: 2`, values in it are text.
- `TSAddWithArgs` and `TSCreateWithArgs` take `Labels` and `Retention`, as with Redis. `TSRange` takes whole
  numbers as its limits, so `-` and `+` need numbers instead.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
