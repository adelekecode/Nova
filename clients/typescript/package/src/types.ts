/** A `Date`, or milliseconds since 1970. */
export type Time = Date | number;

/** Such as `"30s"`, `"24h"`, or `"1h30m"`, or a number of milliseconds. A day is `d`, a week `w`, and 365 days are `y`. */
export type Duration = string | number;

/** What a measurement is about, such as `{ room: "kitchen" }`. Numbers become text. */
export type Labels = { readonly [name: string]: string | number };

/** A measurement to write. */
export interface NewMeasurement {
  readonly metric: string;
  readonly labels?: Labels;
  readonly value: number;
  /** The present time, if it is left out. */
  readonly timestamp?: Time;
}

/** A measurement as it is sent to Nova. */
export interface Measurement {
  readonly metric: string;
  readonly labels: { readonly [name: string]: string };
  readonly value: number;
  /** Milliseconds since 1970. */
  readonly timestamp: number;
}

/** A value at a time. */
export interface Point {
  /** Milliseconds since 1970. */
  timestamp: number;
  value: number;
}

/** A metric with certain labels. */
export interface SeriesName {
  metric: string;
  labels: { [name: string]: string };
}

/** One series in the answer to a query. */
export interface Series extends SeriesName {
  /** Sorted by time. */
  points: Point[];
}

/** Points of a series that could be in an answer, but can't be read on the server. */
export interface Missing extends SeriesName {
  /** The first and the last time in which points are missing, in milliseconds since 1970. */
  start: number;
  end: number;
  /** How many points are missing at most, or `null` if that isn't known. */
  points: number | null;
}

/**
 * The series of an answer to a query. If points that it needs can't be read on the server, it comes without them, and
 * `incomplete` says which. A sum or a count over that time can be too small.
 */
export type QueryAnswer = Series[] & { readonly incomplete: Missing[] };

/** How long points are kept. Limits are texts such as `30d` or `forever`. */
export interface Retention {
  default: string;
  /** Other limits, for what matches a selector such as `temperature{room="kitchen"}`. */
  rules: { selector: string; limit: string }[];
}
