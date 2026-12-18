#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod memory;

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use memory::{InMemoryStore, MemoryEntry};

#[cfg(feature = "postgres")]
pub use postgres::{POSTGRES_INIT_SQL, PostgresStore};

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;
