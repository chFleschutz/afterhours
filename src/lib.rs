//! afterhours: takes the issues of GitHub milestones to one reviewed PR per milestone, a few at
//! once, by running Claude Code sessions on the owner's PC.
//!
//! The core of a project is its driver: [`pipeline::start`] runs it, and [`pipeline::Handle`]
//! is the way in. Every project shares one [`machine::Machine`].

pub mod app;
pub mod awake;
pub mod changes;
pub mod clock;
pub mod engine;
pub mod folder;
pub mod github;
pub mod home;
pub mod host;
pub mod landing;
pub mod launch;
pub mod log;
pub mod machine;
pub mod model;
pub mod picker;
pub mod pipeline;
pub mod plugin;
pub mod project;
pub mod quiet;
pub mod runner;
pub mod shell;
pub mod state;
pub mod store;
pub mod tools;
pub mod transcript;
pub mod view;
pub mod worktree;
