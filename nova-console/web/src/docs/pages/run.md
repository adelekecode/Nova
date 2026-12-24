Nova is open source, and you can run it on your own computer or server. It is one small program without anything else to install. There is no release to download yet, so you build it from its source.

> [!NOTE]
> The [requests over HTTP](write) in these docs are something that Nova Console adds. A Nova that you run yourself is reached with [its own commands](commands), a [Redis client](redis), or the packages for [Python](python), [Node.js](node), and [Rust](rust). It has [requests over HTTP](https://github.com/adelekecode/Nova/blob/main/docs/HTTP.md) too, which differ from these and have to be turned on.

You can also run the console yourself, with its website and accounts. [Its README](https://github.com/adelekecode/Nova/blob/main/nova-console/README.md) has the steps.

## Build and start it

@include README.md#quick-start inner

@include docs/OPERATIONS.md#starting-and-stopping

@include docs/OPERATIONS.md#durability
