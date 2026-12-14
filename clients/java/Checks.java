// The checks in ../checks.txt with Jedis. Run them with ../check.py.

import java.security.SecureRandom;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Scanner;
import java.util.Set;
import java.util.stream.LongStream;
import redis.clients.jedis.CommandArguments;
import redis.clients.jedis.DefaultJedisClientConfig;
import redis.clients.jedis.RedisClient;
import redis.clients.jedis.RedisProtocol;
import redis.clients.jedis.Response;
import redis.clients.jedis.exceptions.JedisConnectionException;
import redis.clients.jedis.exceptions.JedisDataException;
import redis.clients.jedis.timeseries.AggregationType;
import redis.clients.jedis.timeseries.TSCreateParams;
import redis.clients.jedis.timeseries.TSElement;
import redis.clients.jedis.timeseries.TSMGetParams;
import redis.clients.jedis.timeseries.TSMRangeParams;
import redis.clients.jedis.timeseries.TSRangeParams;
import redis.clients.jedis.util.SafeEncoder;

public class Checks {
  static final long HOUR = 3_600_000;
  static boolean failed = false;

  interface Test {
    void run() throws Exception;
  }

  static void check(String name, Test test) {
    try {
      test.run();
      System.out.println("ok " + name);
    } catch (Exception | AssertionError error) {
      failed = true;
      System.out.println("FAILED " + name + ": " + error.toString().replace('\n', ' '));
    }
  }

  static void equal(Object found, Object expected) {
    if (!Objects.equals(found, expected)) {
      throw new AssertionError("expected " + expected + ", got " + found);
    }
  }

  static void refused(Test test, String words) throws Exception {
    try {
      test.run();
    } catch (JedisDataException error) {
      if (error.getMessage().contains(words)) {
        return;
      }
      throw error;
    }
    throw new AssertionError("expected an error with " + words);
  }

  static TSElement point(long timestamp, double value) {
    return new TSElement(timestamp, value);
  }

  /** Sends one of Nova's own commands, and returns the answer as text. */
  static String send(RedisClient client, String name, Object... words) {
    return SafeEncoder.encode((byte[]) client.executeCommand(command(name, words)));
  }

  static CommandArguments command(String name, Object... words) {
    return new CommandArguments(() -> SafeEncoder.encode(name)).addObjects(words);
  }

  public static void main(String[] args) {
    var config = DefaultJedisClientConfig.builder()
        .protocol(args[1].equals("2") ? RedisProtocol.RESP2 : RedisProtocol.RESP3)
        .build();
    try (var client = RedisClient.builder()
        .hostAndPort("127.0.0.1", Integer.parseInt(args[0]))
        .clientConfig(config)
        .build()) {
      run(client);
    }
    System.exit(failed ? 1 : 0);
  }

  @SuppressWarnings("unchecked")
  static void run(RedisClient client) {
    String run = String.format("r%08x", new SecureRandom().nextInt()); // So that names are new in every run.
    String kitchen = run + ":kitchen";
    String cellar = run + ":cellar";
    long start = (System.currentTimeMillis() / 60_000 - 30) * 60_000; // A full minute, half an hour ago.
    long last = start + HOUR;

    check("connects", () -> equal(client.ping(), "PONG"));

    check("creates a series with labels and a retention", () -> {
      var options = TSCreateParams.createParams().retention(HOUR).label("run", run).label("room", "kitchen");
      equal(client.tsCreate(kitchen, options), "OK");
    });

    check("writes a point", () -> equal(client.tsAdd(kitchen, start, 20), start));

    check("writes a point with the time of the server", () -> {
      long written = client.tsAdd(run + ":now", 1);
      equal(Math.abs(written - System.currentTimeMillis()) < 60_000, true);
    });

    check("writes many points in one command", () -> {
      client.tsAdd(cellar, start, 12, TSCreateParams.createParams().label("run", run).label("room", "cellar"));
      var written = client.tsMAdd(
          Map.entry(kitchen, point(start + 1000, 22)),
          Map.entry(kitchen, point(start + 60_000, 25)),
          Map.entry(cellar, point(start + 60_000, 13)));
      equal(written, List.of(start + 1000, start + 60_000, start + 60_000));
    });

    check("writes 10,000 points in one pipeline", () -> {
      try (var pipeline = client.pipelined()) {
        for (int i = 0; i < 10_000; i++) {
          pipeline.tsAdd(run + ":pipeline", start + i, i);
        }
        equal(pipeline.syncAndReturnAll(), LongStream.range(start, start + 10_000).boxed().toList());
      }
      equal(client.tsRange(run + ":pipeline", 0, last).size(), 10_000);
    });

    check("reads the newest point", () -> equal(client.tsGet(kitchen), point(start + 60_000, 25)));

    check("reads a range", () ->
        equal(client.tsRange(kitchen, start, start + 1000), List.of(point(start, 20), point(start + 1000, 22))));

    check("reads a limited number of points", () ->
        equal(client.tsRange(kitchen, TSRangeParams.rangeParams().count(1)), List.of(point(start, 20))));

    check("reads averages per minute", () -> {
      var options = TSRangeParams.rangeParams().aggregation(AggregationType.AVG, 60_000);
      equal(client.tsRange(kitchen, options), List.of(point(start, 21), point(start + 60_000, 25)));
    });

    check("finds series by label", () ->
        equal(client.tsMGet(TSMGetParams.multiGetParams(), "run=" + run).keySet(), Set.of(cellar, kitchen)));

    check("reads ranges by label", () -> {
      var options = TSMRangeParams.multiRangeParams(start, last).withLabels().filter("run=" + run, "room=cellar");
      var found = client.tsMRange(options);
      equal(found.keySet(), Set.of(cellar));
      equal(found.get(cellar).getLabels(), Map.of("run", run, "room", "cellar"));
      equal(found.get(cellar).getElements(), List.of(point(start, 12), point(start + 60_000, 13)));
    });

    check("finds series by the labels in their names", () -> {
      String hall = String.format("%s:named{run=\"%sn\",room=\"hall\"}", run, run);
      String attic = String.format("%s:named{run=\"%sn\",room=\"attic\"}", run, run);
      equal(send(client, "WRITE", hall, start, "18"), "OK");
      equal(send(client, "WRITE", attic, start, "30"), "OK");
      var found = client.tsMGet(TSMGetParams.multiGetParams(), "run=" + run + "n", "room=attic");
      equal(found.keySet(), Set.of(String.format("%s:named{room=\"attic\",run=\"%sn\"}", run, run)));
    });

    check("replaces a value that is written again", () -> {
      equal(client.tsAdd(kitchen, start, 20.5), start);
      equal(client.tsRange(kitchen, start, start), List.of(point(start, 20.5)));
    });

    check("hides points that are older than the retention", () -> {
      client.tsCreate(run + ":old", TSCreateParams.createParams().retention(HOUR));
      try {
        client.tsAdd(run + ":old", start - 2 * HOUR, 1);
      } catch (JedisDataException refused) {
        // It may be refused at once.
      }
      client.tsAdd(run + ":old", start, 1);
      equal(client.tsRange(run + ":old", 0, last), List.of(point(start, 1)));
    });

    check("sets a retention for a metric", () -> {
      equal(send(client, "RETENTION", "SET", run + ":rule", "30d"), "OK");
      equal(send(client, "RETENTION").contains(run + ":rule 30d"), true);
    });

    check("runs a query of Nova", () ->
        equal(send(client, "QUERY", run + ":named", start, start, "AVG", "COMBINED"),
            String.format("SERIES 1 %s:named 1 %d 24", run, start)));

    check("reports an unknown command", () -> refused(() -> client.get("a"), "unknown command"));

    check("reports a wrong value", () ->
        refused(() -> send(client, "TS.ADD", kitchen, start, "warm"), "value"));

    check("reports one wrong command in a pipeline and carries out the others", () -> {
      Response<Long> one;
      Response<Object> two;
      Response<Long> three;
      try (var pipeline = client.pipelined()) {
        one = pipeline.tsAdd(run + ":mixed", start, 1);
        two = pipeline.sendCommand(command("TS.ADD", run + ":mixed", start, "warm"));
        three = pipeline.tsAdd(run + ":mixed", start + 1, 2);
        pipeline.sync();
      }
      equal(one.get(), start);
      refused(two::get, "value");
      equal(three.get(), start + 1);
    });

    check("works again after the server restarted", () -> {
      System.out.println("restart");
      new Scanner(System.in).nextLine();
      // The first attempts can fail. Writing the same point again is safe.
      for (int attempt = 0; attempt < 50; attempt++) {
        try {
          equal(client.tsAdd(kitchen, start + 120_000, 24), start + 120_000);
          return;
        } catch (JedisConnectionException lost) {
          Thread.sleep(200);
        }
      }
      throw new AssertionError("no connection after 10 seconds");
    });

    check("still has every point after that", () ->
        equal(client.tsRange(kitchen, 0, last), List.of(
            point(start, 20.5), point(start + 1000, 22), point(start + 60_000, 25), point(start + 120_000, 24))));
  }
}
