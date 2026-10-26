//! Live mode: the owner's microphone and the call's system audio transcribed
//! into one Claude Code session.
//!
//! This is the first, dependency-free slice: the Claude session target
//! registry (`diktor live targets`), the PipeWire sink listing
//! (`diktor live sinks`) and the durable transcript journal. Capture,
//! delivery, rotation and UI are not implemented yet.
pub mod journal;
pub mod registry;
pub mod sinks;
pub mod target;
