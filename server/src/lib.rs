//! Shepherd server: a self-hosted web filter for kids' devices.

pub mod alerts;
pub mod allow;
pub mod api;
pub mod ban;
pub mod blocklist;
pub mod config;
pub mod db;
pub mod feeds;
mod mcp;
pub mod scoring;
pub mod urlhost;
