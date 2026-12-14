Nova is open source, and you can run it on your own computer or server. It is one small program without anything else to install. There is no release to download yet, so you build it from its source.

> [!NOTE]
> The [requests over HTTP](write) in these docs are something that Nova Console adds. A Nova that you run yourself is reached with [its own commands](commands), a [Redis client](redis), or the packages for [Python](python), [Node.js](node), and [Rust](rust). Requests over HTTP are planned.

## Build and start it

@include README.md#quick-start inner

@include docs/OPERATIONS.md#starting-and-stopping

@include docs/OPERATIONS.md#durability
