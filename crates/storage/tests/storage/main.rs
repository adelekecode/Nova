//! Tests of segment files and the store. They share one binary to keep builds small.

mod backup;
mod backup_writer;
mod descriptions;
mod golden;
mod index_copy;
mod layout;
mod manifest;
mod merge;
mod repair;
mod rules;
mod segment_copy;
mod segments;
mod store;
