import type { Measurement } from "./types.ts";

/** Every error of this package, except for a wrong name, number, or time, which is a `TypeError` or `RangeError`. */
export class NovaError extends Error {
  static {
    this.prototype.name = "NovaError";
  }
}

/** Nova can't be reached, the connection was lost, or no answer came. If the system said why, that is the `cause`. */
export class NotConnected extends NovaError {
  static {
    this.prototype.name = "NotConnected";
  }
}

/** Nova refused something. `code` stays the same in later versions, unlike the message. */
export class ServerError extends NovaError {
  static {
    this.prototype.name = "ServerError";
  }

  /** What went wrong, such as `SERIES_LIMIT`. COMMANDS.md in Nova's repository lists all codes. */
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}

/** The server doesn't know a command, because it is older than this package or was built without a part of Nova. */
export class MissingFeature extends ServerError {
  static {
    this.prototype.name = "MissingFeature";
  }

  /** What the server lacks, such as `rollups`. */
  readonly feature: string;
  /** The version of Nova that the server has. */
  readonly version: string;

  constructor(feature: string, version: string) {
    super("UNKNOWN_COMMAND", `this needs a server with ${feature}; this one has version ${version}`);
    this.feature = feature;
    this.version = version;
  }
}

/** The server answered with something that Nova doesn't answer, or that JavaScript can't represent. */
export class UnexpectedAnswer extends NovaError {
  static {
    this.prototype.name = "UnexpectedAnswer";
  }
}

/**
 * Nova didn't confirm that some measurements are stored. The `cause` says why.
 *
 * If the connection was lost, or a server answered `NO_MAJORITY`, they can be stored anyway. Writing them again is safe.
 */
export class NotStored extends NovaError {
  static {
    this.prototype.name = "NotStored";
  }

  /** The measurements without a confirmation. `writeMany` takes them as they are. */
  readonly points: Measurement[];
  /** Whether a writer keeps them and goes on trying. If not, they are only here. */
  readonly stillWaiting: boolean;
  /** Whether a server answered `NO_MAJORITY` to some of them, so that they may have been stored. */
  readonly mayBeStored: boolean;

  constructor(message: string, points: Measurement[], stillWaiting: boolean, cause?: unknown, mayBeStored = false) {
    // Often only the message is logged.
    super(cause instanceof Error ? `${message}: ${cause.message}` : message, cause === undefined ? undefined : { cause });
    this.points = points;
    this.stillWaiting = stillWaiting;
    this.mayBeStored = mayBeStored;
  }
}
