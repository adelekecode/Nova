# Nova from Go

Use [go-redis](https://github.com/redis/go-redis), the usual Redis client:

```bash
go get github.com/redis/go-redis/v9
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)):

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
	kitchen := `temperature{room="kitchen"}`
	cellar := `temperature{room="cellar"}`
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
			pipeline.TSAdd(ctx, "clicks", day+second*1000, 2)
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
	fmt.Println("clicks", read("clicks", &redis.TSRangeOptions{Aggregator: redis.Sum, BucketDuration: 30 * minute}))

	// Find series by label.
	found, err := nova.TSMGet(ctx, []string{"room=(kitchen,cellar)"}).Result()
	if err != nil {
		log.Fatal(err)
	}
	for _, name := range slices.Sorted(maps.Keys(found)) {
		newest := found[name][1].([]any) // The time and the value.
		fmt.Println("newest", name, newest[1])
	}

	// Use Nova's own commands. This one combines all rooms.
	answer, err := nova.Do(ctx, "QUERY", "temperature", day, end, "MAX", "COMBINED").Text()
	if err != nil {
		log.Fatal(err)
	}
	words := strings.Fields(answer)
	fmt.Println("warmest", words[len(words)-1])

	// Keep temperatures for 30 days.
	if err := nova.Do(ctx, "RETENTION", "SET", "temperature", "30d").Err(); err != nil {
		log.Fatal(err)
	}

	// An error of the server is a redis.Error, and its text starts with a code.
	if err := nova.TSGet(ctx, `temperature{room="attic"}`).Err(); err != nil {
		fmt.Println("error", err)
	}
}
```

It prints:

```text
kitchen [20 21 25]
average [22]
clicks [3600 3600]
newest temperature{room="cellar"} 12
newest temperature{room="kitchen"} 25
warmest 25
error ERR TSDB: the key does not exist
```

## Good to know

- **Use `Pipelined`, not `TxPipelined`.** Nova has no transactions.
- **It is safe to write a point again.** The same time and value change nothing, and another value replaces the old
  one. go-redis relies on this: when the connection is lost, it connects again and repeats the command, up to
  3 times (`MaxRetries`). Afterwards you get the error, and can repeat it yourself.
- **Send the time with every point** if you want that. With `"*"`, the server takes its present time, so writing
  again can add a second point.
- `TSMGet` and `TSMRange` give the answer as it arrives. With `Protocol: 2`, values in it are text.
- `TSAddWithArgs` and `TSCreateWithArgs` take `Labels` and `Retention`, as with Redis. `TSRange` takes whole
  numbers as its limits, so `-` and `+` need numbers instead.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
