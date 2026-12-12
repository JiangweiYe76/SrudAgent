//! Writing a session's log: the append-only record behind every session.
//!
//! # The ordering rule
//!
//! A record is written and flushed **before** the event announcing it goes out.
//! The other order loses data: a crash in between leaves the consumer showing
//! something the log does not have, and rebuilding from the log drops it.
//!
//! That rule is not left to the caller. [`SessionLogWriter::record`] performs the
//! write, the flush, and only then returns so the caller may emit — and the turn
//! loop reaches the sink through exactly one call. Six write sites each remembering
//! the order would be six chances to get it backwards, and the mistake is
//! invisible until a crash, which no test reproduces by accident.
//!
//! # What is not here
//!
//! No index, no lookup, no recovery. This writes a log and reads it back; what a
//! consumer builds from that is its own business.

mod attachments;
mod loader;
mod read;
mod summary;
mod writer;

pub use attachments::directory as attachments_dir;
pub use loader::{load, load_running, LoadError, Loaded, TurnEnd};
pub use read::{read, ReadEntry, ReadLog, SkipReason, SkippedLine};
pub use summary::{origin, summarize, Origin, Summary};
pub use writer::{SessionLogWriter, SessionWriter};

pub(crate) use loader::unanswered_text;

#[cfg(test)]
mod tests;
