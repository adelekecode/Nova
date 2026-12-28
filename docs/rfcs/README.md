# Nova RFCs

Request for Comments documents will record consequential design decisions before implementation.
Use an RFC for changes to:

- Persistent file formats
- Durability or consistency guarantees
- Public protocols and APIs
- Query semantics
- Replication, failover, and cluster behavior
- Contributor governance

An RFC should explain the problem, goals, non-goals, proposed design, alternatives, failure modes,
compatibility, observability, security, testing, rollout, and unresolved questions.

Copy [the template](template.md) to the next number.

- [0001: Segment storage](0001-segment-storage.md)
- [0002: Query semantics](0002-query-semantics.md)
- [0003: Labels in commands and the log](0003-labels.md)
- [0004: Merging segments](0004-merging-segments.md)
- [0005: Serving queries](0005-serving-queries.md)
- [0006: Health and metrics](0006-health-and-metrics.md)
- [0007: Durability modes](0007-durability-modes.md)
- [0008: Data expiry](0008-data-expiry.md)
- [0009: Redis clients](0009-redis-clients.md)
- [0010: Passwords and encryption](0010-passwords-and-encryption.md)
- [0011: Seeing what a database contains](0011-listing-names.md)
- [0012: Full and slow disks](0012-full-and-slow-disks.md)
- [0013: Deleting points and series](0013-deleting-points.md)
- [0014: Segment format, version 2](0014-segment-format-2.md)
- [0015: Write and query over HTTP](0015-http.md)
- [0016: Longer names and labels](0016-longer-names-and-labels.md)
- [0017: Receive data from Prometheus](0017-receive-data-from-prometheus.md)
- [0018: Answer PromQL queries](0018-promql.md)
- [0019: Rollups](0019-rollups.md)
- [0020: Backup and restore](0020-backup-and-restore.md)
- [0021: Replication](0021-replication.md)
- [0022: Protocol versions](0022-protocol-versions.md)
- [0023: Upgrades and older files](0023-upgrades.md) (proposed)
- [0024: Queries on several cores](0024-queries-on-several-cores.md) (proposed)
- [0025: Store the index, or not](0025-store-the-index.md)
- [0026: Automatic failover](0026-automatic-failover.md)
- [0027: Previews and a record of administrative commands](0027-previews-and-record.md)
- [0028: Partitioning series across servers](0028-partitioning.md) (draft)
