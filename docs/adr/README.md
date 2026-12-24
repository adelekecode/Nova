# Architecture decision records

A record keeps one decision, the reasons for it, and what it costs, so that nobody has to
reconstruct them later. Write one when a choice would be expensive to reverse or would puzzle the next
person to read the code.

An [RFC](../rfcs/README.md) proposes a design in full before it is built. A record is short, and can be
written once the decision is made. Formats, protocols, and guarantees need an RFC. If the RFC already
explains the decision, it doesn't need a record too.

Copy [the template](template.md) to the next number. Don't rewrite an accepted record when the decision
changes. Add a new one, and mark the old one as superseded.

| Record | Status |
| --- | --- |
| [0001: Share each log sync between concurrent writes](0001-group-commit.md) | Accepted |
| [0002: Keep one writer instead of shards](0002-single-writer.md) | Accepted |
| [0003: Read blocks with positioned reads into reused memory, and check them with wide loops](0003-reading-blocks.md) | Accepted |
