//! Comic Sol Studio: a full-stack creator application built directly on the Comic Sol engine.

pub mod api;
pub mod auth;
pub mod config;
pub mod database;
pub mod engine;
pub mod error;
pub mod middleware;
pub mod providers;
pub mod services;
pub mod shutdown;
pub mod tooling;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
