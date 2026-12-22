//! `pitwall`: one terminal panel for every coding agent. The binary is in `main.rs`; the modules
//! live in this library so integration tests can reach them.

pub mod app;
pub mod assignments;
pub mod config;
pub mod display;
pub mod evals;
pub mod events;
pub mod github;
pub mod graph;
pub mod guide;
pub mod kinds;
pub mod labels;
pub mod launch;
pub mod lock;
pub mod palette;
pub mod report;
pub mod service;
pub mod state;
mod store;
pub mod tail;
pub mod tmux;
pub mod tui;
pub mod views;
pub mod workspace;
pub mod workspace_cmd;
