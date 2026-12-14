// The checks in ../checks.txt with go-redis. Run them with ../check.py.
package main

import (
	"bufio"
	"context"
	"errors"
	"fmt"
	"maps"
	"math/rand/v2"
	"net"
	"os"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/redis/go-redis/v9"
)

const hour = 3_600_000

var (
	ctx    = context.Background()
	failed = false
)

type point = redis.TSTimestampValue

func check(name string, test func() error) {
	if err := test(); err != nil {
		failed = true
		fmt.Printf("FAILED %s: %q\n", name, err)
		return
	}
	fmt.Printf("ok %s\n", name)
}

// equal compares an answer with what was expected. It takes the error as well, to fit around a call.
func equal[T any](expected T) func(T, error) error {
	return func(found T, err error) error {
		if err == nil && !reflect.DeepEqual(found, expected) {
			err = fmt.Errorf("expected %v, got %v", expected, found)
		}
		return err
	}
}

// refused checks that an answer is an error of the server, with the given words.
func refused(err error, words string) error {
	var answer redis.Error
	if errors.As(err, &answer) && strings.Contains(err.Error(), words) {
		return nil
	}
	return fmt.Errorf("expected an error with %q, got %v", words, err)
}

func main() {
	protocol, err := strconv.Atoi(os.Args[2])
	if err != nil {
		panic(err)
	}
	client := redis.NewClient(&redis.Options{Addr: net.JoinHostPort("127.0.0.1", os.Args[1]), Protocol: protocol})
	defer client.Close()

	run := fmt.Sprintf("r%08x", rand.Uint32()) // So that names are new in every run.
	kitchen, cellar := run+":kitchen", run+":cellar"
	start := (int(time.Now().Unix())/60 - 30) * 60_000 // A full minute, half an hour ago.
	at := func(offset int, value float64) point {
		return point{Timestamp: int64(start + offset), Value: value}
	}
	// The client takes whole numbers as the limits of a range, so `-` and `+` need numbers of their own.
	first, last := 0, start+hour

	check("connects", func() error { return equal("PONG")(client.Ping(ctx).Result()) })

	check("creates a series with labels and a retention", func() error {
		labels := map[string]string{"run": run, "room": "kitchen"}
		options := &redis.TSOptions{Retention: hour, Labels: labels}
		return equal("OK")(client.TSCreateWithArgs(ctx, kitchen, options).Result())
	})

	check("writes a point", func() error { return equal(int64(start))(client.TSAdd(ctx, kitchen, start, 20).Result()) })

	check("writes a point with the time of the server", func() error {
		written, err := client.TSAdd(ctx, run+":now", "*", 1).Result()
		if distance := time.Since(time.UnixMilli(written)).Abs(); err == nil && distance > time.Minute {
			err = fmt.Errorf("the time is %v away", distance)
		}
		return err
	})

	check("writes many points in one command", func() error {
		options := &redis.TSOptions{Labels: map[string]string{"run": run, "room": "cellar"}}
		if err := client.TSAddWithArgs(ctx, cellar, start, 12, options).Err(); err != nil {
			return err
		}
		points := [][]any{{kitchen, start + 1000, 22}, {kitchen, start + 60_000, 25}, {cellar, start + 60_000, 13}}
		expected := []int64{int64(start + 1000), int64(start + 60_000), int64(start + 60_000)}
		return equal(expected)(client.TSMAdd(ctx, points).Result())
	})

	check("writes 10,000 points in one pipeline", func() error {
		answers, err := client.Pipelined(ctx, func(pipeline redis.Pipeliner) error {
			for i := range 10_000 {
				pipeline.TSAdd(ctx, run+":pipeline", start+i, float64(i))
			}
			return nil
		})
		if err != nil {
			return err
		}
		for i, answer := range answers {
			if written := answer.(*redis.IntCmd).Val(); written != int64(start+i) {
				return fmt.Errorf("answer %d is %d", i, written)
			}
		}
		points, err := client.TSRange(ctx, run+":pipeline", first, last).Result()
		return equal(10_000)(len(points), err)
	})

	check("reads the newest point", func() error { return equal(at(60_000, 25))(client.TSGet(ctx, kitchen).Result()) })

	check("reads a range", func() error {
		return equal([]point{at(0, 20), at(1000, 22)})(client.TSRange(ctx, kitchen, start, start+1000).Result())
	})

	check("reads a limited number of points", func() error {
		options := &redis.TSRangeOptions{Count: 1}
		return equal([]point{at(0, 20)})(client.TSRangeWithArgs(ctx, kitchen, first, last, options).Result())
	})

	check("reads averages per minute", func() error {
		options := &redis.TSRangeOptions{Aggregator: redis.Avg, BucketDuration: 60_000}
		return equal([]point{at(0, 21), at(60_000, 25)})(client.TSRangeWithArgs(ctx, kitchen, first, last, options).Result())
	})

	check("finds series by label", func() error {
		found, err := client.TSMGet(ctx, []string{"run=" + run}).Result()
		return equal([]string{cellar, kitchen})(slices.Sorted(maps.Keys(found)), err)
	})

	check("reads ranges by label", func() error {
		options := &redis.TSMRangeOptions{WithLabels: true}
		found, err := client.TSMRangeWithArgs(ctx, start, start+hour, []string{"run=" + run, "room=cellar"}, options).Result()
		if err != nil {
			return err
		}
		if len(found) != 1 || len(found[cellar]) == 0 {
			return fmt.Errorf("got %v", found)
		}
		// The client passes on the answer as it is: the labels first, and the points last. Version 2 of the
		// protocol has pairs in place of a map, and values as text.
		labels := fmt.Sprint(found[cellar][0])
		for _, label := range []string{run, "room", "cellar"} {
			if !strings.Contains(labels, label) {
				return fmt.Errorf("%q isn't in the labels %s", label, labels)
			}
		}
		points := found[cellar][len(found[cellar])-1]
		expected := fmt.Sprintf("[[%d 12] [%d 13]]", start, start+60_000)
		return equal(expected)(fmt.Sprint(points), nil)
	})

	check("finds series by the labels in their names", func() error {
		for room, value := range map[string]int{"hall": 18, "attic": 30} {
			series := fmt.Sprintf(`%s:named{run="%sn",room="%s"}`, run, run, room)
			if err := equal[any]("OK")(client.Do(ctx, "WRITE", series, start, value).Result()); err != nil {
				return err
			}
		}
		found, err := client.TSMGet(ctx, []string{"run=" + run + "n", "room=attic"}).Result()
		expected := []string{fmt.Sprintf(`%s:named{room="attic",run="%sn"}`, run, run)}
		return equal(expected)(slices.Sorted(maps.Keys(found)), err)
	})

	check("replaces a value that is written again", func() error {
		if err := equal(int64(start))(client.TSAdd(ctx, kitchen, start, 20.5).Result()); err != nil {
			return err
		}
		return equal([]point{at(0, 20.5)})(client.TSRange(ctx, kitchen, start, start).Result())
	})

	check("hides points that are older than the retention", func() error {
		old := run + ":old"
		if err := client.TSCreateWithArgs(ctx, old, &redis.TSOptions{Retention: hour}).Err(); err != nil {
			return err
		}
		client.TSAdd(ctx, old, start-2*hour, 1) // It may be refused at once.
		if err := client.TSAdd(ctx, old, start, 1).Err(); err != nil {
			return err
		}
		return equal([]point{at(0, 1)})(client.TSRange(ctx, old, first, last).Result())
	})

	check("sets a retention for a metric", func() error {
		if err := equal[any]("OK")(client.Do(ctx, "RETENTION", "SET", run+":rule", "30d").Result()); err != nil {
			return err
		}
		rules, err := client.Do(ctx, "RETENTION").Text()
		return equal(true)(strings.Contains(rules, run+":rule 30d"), err)
	})

	check("runs a query of Nova", func() error {
		expected := fmt.Sprintf("SERIES 1 %s:named 1 %d 24", run, start)
		return equal(expected)(client.Do(ctx, "QUERY", run+":named", start, start, "AVG", "COMBINED").Text())
	})

	check("reports an unknown command", func() error { return refused(client.Get(ctx, "a").Err(), "unknown command") })

	check("reports a wrong value", func() error {
		return refused(client.Do(ctx, "TS.ADD", kitchen, start, "warm").Err(), "value")
	})

	check("reports one wrong command in a pipeline and carries out the others", func() error {
		pipeline, mixed := client.Pipeline(), run+":mixed"
		one := pipeline.TSAdd(ctx, mixed, start, 1)
		two := pipeline.Do(ctx, "TS.ADD", mixed, start, "warm")
		three := pipeline.TSAdd(ctx, mixed, start+1, 2)
		if _, err := pipeline.Exec(ctx); err == nil {
			return errors.New("expected an error")
		}
		return errors.Join(one.Err(), refused(two.Err(), "value"), three.Err())
	})

	check("works again after the server restarted", func() error {
		fmt.Println("restart")
		if _, err := bufio.NewReader(os.Stdin).ReadString('\n'); err != nil {
			return err
		}
		// The first attempts can fail. Writing the same point again is safe.
		var err error
		for range 50 {
			if err = client.TSAdd(ctx, kitchen, start+120_000, 24).Err(); err == nil {
				return nil
			}
			time.Sleep(200 * time.Millisecond)
		}
		return err
	})

	check("still has every point after that", func() error {
		expected := []point{at(0, 20.5), at(1000, 22), at(60_000, 25), at(120_000, 24)}
		return equal(expected)(client.TSRange(ctx, kitchen, first, last).Result())
	})

	if failed {
		os.Exit(1)
	}
}
