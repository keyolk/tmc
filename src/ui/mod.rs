//! The terminal UI.
//!
//! `model` holds what is shown and how it responds; `render` and `app` deal
//! with ratatui and the terminal. The split is what makes the interesting
//! behaviour testable without a terminal.

pub mod app;
pub mod arrange;
pub mod clipboard;
mod commands;
mod drag;
pub mod grab;
mod guard;
pub mod keys;
pub(crate) mod link;
pub mod model;
mod mouse;
mod preview_links;
pub mod ps;
pub mod remote;
pub mod render;
mod selection;
pub mod snapshot;
mod split;
#[cfg(test)]
mod split_tests;
pub mod state;
pub mod status;
pub mod theme;
mod worker;
