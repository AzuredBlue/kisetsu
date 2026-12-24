//! The app's logic on top of the database and the clients. A service takes a [`context::Context`]
//! and does its work synchronously; it never commits.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod addshow;
pub mod adoption;
pub mod backfill;
pub mod backup;
pub mod context;
pub mod cycle;
pub mod downloads;
pub mod error;
pub mod events;
pub mod facts;
#[cfg(any(test, feature = "fakes"))]
pub mod fakes;
pub mod feed_migration;
pub mod feeds;
pub mod feedsync;
pub mod grab;
pub mod ingest;
pub mod legacy;
pub mod library;
pub mod manual;
pub mod notices;
pub mod older_files;
pub mod paths;
pub mod profiles;
pub mod push;
pub mod shows;
pub mod tags;
pub mod watched;

pub use error::{Error, Result};
