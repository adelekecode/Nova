# Nova from Java

Use [Jedis](https://github.com/redis/jedis), a usual Redis client:

```xml
<dependency>
  <groupId>redis.clients</groupId>
  <artifactId>jedis</artifactId>
  <version>8.1.0</version>
</dependency>
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)):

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
      String kitchen = "temperature{room=\"kitchen\"}";
      String cellar = "temperature{room=\"cellar\"}";
      long minute = 60_000;
      long day = System.currentTimeMillis() / 86_400_000 * 86_400_000; // Midnight today, in UTC.
      long end = day + 60 * minute - 1; // The end of the first hour.

      // Write a point. The series doesn't have to exist.
      nova.tsAdd(kitchen, day, 20);

      // Write several points in one command.
      nova.tsMAdd(
          Map.entry(kitchen, new TSElement(day + minute, 21)),
          Map.entry(kitchen, new TSElement(day + 2 * minute, 25)),
          Map.entry(cellar, new TSElement(day, 12)));

      // Write thousands of points in one pipeline.
      try (var pipeline = nova.pipelined()) {
        for (int second = 0; second < 3600; second++) {
          pipeline.tsAdd("clicks", day + second * 1000, 2);
        }
        pipeline.sync();
      }

      // Read a range, averages per hour, and sums per half an hour.
      var hour = TSRangeParams.rangeParams(day, end);
      print("kitchen", nova.tsRange(kitchen, hour));
      print("average", nova.tsRange(kitchen, hour.aggregation(AggregationType.AVG, 60 * minute)));
      print("clicks", nova.tsRange("clicks", hour.aggregation(AggregationType.SUM, 30 * minute)));

      // Find series by label.
      var found = nova.tsMGet(TSMGetParams.multiGetParams(), "room=(kitchen,cellar)");
      new TreeMap<>(found).forEach((name, newest) ->
          System.out.println("newest " + name + " " + newest.getElement().getValue()));

      // Use Nova's own commands. This one combines all rooms.
      String[] answer = send(nova, "QUERY", "temperature", day, end, "MAX", "COMBINED").split(" ");
      System.out.println("warmest " + answer[answer.length - 1]);

      // Keep temperatures for 30 days.
      send(nova, "RETENTION", "SET", "temperature", "30d");

      // An error of the server is a JedisDataException.
      try {
        nova.tsGet("temperature{room=\"attic\"}");
      } catch (JedisDataException error) {
        System.out.println("error " + error.getMessage());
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
newest temperature{room="cellar"} 12.0
newest temperature{room="kitchen"} 25.0
warmest 25
error ERR TSDB: the key does not exist
```

## Good to know

- **Use `pipelined()`, not `multi()`.** Nova has no transactions.
- **It is safe to write a point again.** The same time and value change nothing, and another value replaces the old
  one. This matters here because `RedisClient` doesn't repeat a command by itself. When the connection is lost, you
  get a `JedisConnectionException`. Repeat the command, and the client connects again. After a restart of the server
  this can happen once for each connection that was open.
- **Send the time with every point** if you want that. `tsAdd` without a time takes the server's present time, so
  writing again can add a second point.
- `tsAdd` and `tsCreate` take labels and a retention, as with Redis.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
