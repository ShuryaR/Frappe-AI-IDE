//! Pure Rust core engine for Frappe Studio (Benchpress).
//!
//! Intentionally free of GPUI/UI dependencies so discovery, port isolation, process lifecycle,
//! site/app management, debugger config generation, and the MCP server can be tested quickly
//! and reused across both the UI and ACP tooling.

pub mod app_scaffolder;
pub mod bench_discovery;
pub mod bench_runner;
pub mod debugger_config;
pub mod health_checker;
pub mod mcp;
pub mod oobe_credentials;
pub mod pilot;
pub mod port_allocator;
pub mod process_registry;
pub mod runtime_resolver;
pub mod secret_scrubber;
pub mod site_manager;
pub mod types;

pub use types::*;
