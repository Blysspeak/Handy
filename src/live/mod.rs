//! Live mode: the owner's microphone and the call's system audio transcribed
//! into one Claude Code session.
//!
//! This slice owns the live core: capture (`capture`), the two-model runner,
//! segment bounding, the transcript journal and the visible run state
//! (`runner`), the Claude session target registry (`diktor live targets`), the
//! PipeWire sink listing (`diktor live sinks`), and the one-microphone guard
//! (`mode`). Delivery, rotation and UI are not implemented yet.
pub mod capture;
pub mod journal;
pub mod mode;
pub mod registry;
pub mod runner;
pub mod sinks;
pub mod target;
