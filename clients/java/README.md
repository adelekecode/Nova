# Nova from Java

Use [Jedis](https://github.com/redis/jedis), a usual Redis client:

```xml
<dependency>
  <groupId>redis.clients</groupId>
  <artifactId>jedis</artifactId>
  <version>8.1.0</version>
</dependency>
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)). Its metrics begin
with `nova_example_`, so it changes no data of yours.

```java
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import redis.clients.jedis.CommandArguments;
import redis.clients.jedis.RedisClient;
import redis.clients.jedis.exceptions.JedisDataException;
import redis.clients.jedis.timeseries.AggregationType;
import redis.clients.jedis.timeseries.TSElement;
import redis.clients.jedis.timeseries.TSMGetParams;
import redis.clients.jedis.timeseries.TSRangeParams;
import redis.clients.jedis.util.SafeEncoder;

public class Guide {
  @SuppressWarnings("unchecked")
  public static void main(String[] args) {
    try (var nova = RedisClient.create("localhost", 7422)) {
      // A series is a name with labels. Times are in milliseconds since 1970.
      String kitchen = "nova_example_temperature{room=\"kitchen\"}";
      String cellar = "nova_example_temperature{room=\"cellar\"}";
      long minute = 60_000;
      long day = System.currentTimeMillis() / 86_400_000 * 86_400_000; // Midnight today, in UTC.
      long end = day + 60 * minute - 1; // The end of the first hour.

      // Write a point. The series doesn't have to exist.
      nova.tsAdd(kitchen, day, 20);

      // Write several points in one command.
      check(nova.tsMAdd(
          Map.entry(kitchen, new TSElement(day + minute, 21)),
          Map.entry(kitchen, new TSElement(day + 2 * minute, 25)),
          Map.entry(cellar, new TSElement(day, 12))));

      // Write thousands of points in one pipeline.
      try (var pipeline = nova.pipelined()) {
        for (int second = 0; second < 3600; second++) {
          pipeline.tsAdd("nova_example_clicks", day + second * 1000, 2);
        }
        check(pipeline.syncAndReturnAll());
      }

      // Read a range, averages per hour, and sums per half an hour.
      var hour = TSRangeParams.rangeParams(day, end);
      print("kitchen", nova.tsRange(kitchen, hour));
      print("average", nova.tsRange(kitchen, hour.aggregation(AggregationType.AVG, 60 * minute)));
      print("clicks", nova.tsRange("nova_example_clicks", hour.aggregation(AggregationType.SUM, 30 * minute)));

      // Find series by label.
      var found = nova.tsMGet(TSMGetParams.multiGetParams(), "room=(kitchen,cellar)");
      new TreeMap<>(found).forEach((name, newest) ->
          System.out.println("newest " + name + " " + newest.getElement().getValue()));

      // Use Nova's own commands. This one combines all rooms: SERIES 1 <metric> 1 <time> <value>, or SERIES 0.
      var answer = List.of(send(nova, "QUERY", "nova_example_temperature", day, end, "MAX", "COMBINED").split(" "));
      System.out.println("warmest " + (answer.get(1).equals("1") ? answer.get(5) : "unknown"));
      if (answer.contains("INCOMPLETE")) {
        System.out.println("The server can't read some of the points.");
      }

      // Keep temperatures for 30 days.
      send(nova, "RETENTION", "SET", "nova_example_temperature", "30d");

      // An error of the server is a JedisDataException.
      try {
        nova.tsGet("nova_example_temperature{room=\"attic\"}");
      } catch (JedisDataException error) {
        System.out.println("error " + error.getMessage());
      }
    }
  }

  // What the server refused has an error in its place, which Jedis doesn't throw.
  static void check(List<?> answers) {
    for (Object answer : answers) {
      if (answer instanceof JedisDataException error) {
        throw error;
      }
    }
  }

  static String send(RedisClient nova, String name, Object... words) {
    var command = new CommandArguments(() -> SafeEncoder.encode(name)).addObjects(words);
    return SafeEncoder.encode((byte[]) nova.executeCommand(command));
  }

  static void print(String name, List<TSElement> points) {
    System.out.println(name + " " + points.stream().map(TSElement::getValue).toList());
  }
}
```

It prints:

```text
kitchen [20.0, 21.0, 25.0]
average [22.0]
clicks [3600.0, 3600.0]
newest nova_example_temperature{room="cellar"} 12.0
newest nova_example_temperature{room="kitchen"} 25.0
warmest 25
error ERR TSDB: the key does not exist
```

## Good to know

- **Use `pipelined()`, not `multi()`.** Nova has no transactions.
- **With a password**, use `RedisClient.create("localhost", 7422, "default", "...")`, where `default` is the user unless
  you have [others](../../docs/OPERATIONS.md#users). [Encrypted connections](../../docs/OPERATIONS.md#encryption) have a
  port of their own: `RedisClient.create("rediss://user:password@nova.example:7425")`, with two `s`. For a certificate
  that you [made yourself](../../docs/guides/network.md#2-make-a-certificate), run `keytool -importcert -noprompt -alias
  nova -file cert.pem -keystore nova.p12 -storepass changeit`, and start the program with
  `-Djavax.net.ssl.trustStore=nova.p12 -Djavax.net.ssl.trustStorePassword=changeit`.
- **Look at the answers of `tsMAdd` and of a pipeline**, as `check` does above. If single points are refused, such as
  for a wrong name, nothing is thrown, and the others are stored. Take the answers of `tsMAdd` as `Object`: although it
  promises a `List<Long>`, an error in it is a `JedisDataException`, so `for (Long time : answers)` ends with a
  `ClassCastException`. After `pipeline.sync()`, only `get()` on each `Response` shows an error.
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
  let one program write each series. This matters here because `RedisClient` doesn't repeat a command by itself. When
  the connection is lost, you get a `JedisConnectionException`. Repeat the command, and the client connects again. After
  a restart of the server this can happen once for each connection that was open.
- **Send the time with every point** if you want that. `tsAdd` without a time takes the server's present time, so
  writing again can add a second point.
- `tsAdd` and `tsCreate` take labels and a retention, as with Redis.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
