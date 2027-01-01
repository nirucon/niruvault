//! NIRUVAULT: project-aware sync of DAW projects and sample libraries
//! between computers through a server over SSH. See docs/DESIGN.md.

pub mod agent;
pub mod cli;
pub mod client;
pub mod config;
pub mod decide;
pub mod engine;
pub mod gui;
pub mod hash;
pub mod ignore;
pub mod ipc;
pub mod log;
pub mod manifest;
pub mod materialize;
pub mod proto;
pub mod scan;
pub mod serve;
pub mod store;
pub mod userlib;
pub mod util;
