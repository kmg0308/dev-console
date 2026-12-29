//! TokenMeter domain and persistence code. This crate has no Tauri or React dependency.

mod atomic_file;
mod process_util;

pub mod account;
pub mod account_service;
pub mod aggregation;
pub mod antigravity_account;
pub mod cache;
pub mod claude_account;
pub mod cleanup;
pub mod cleanup_archive;
pub mod dashboard;
pub mod hermes;
pub mod limit_sync;
pub mod models;
pub mod parser;
pub mod scanner;
pub mod settings;
pub mod sync;
pub mod sync_queue;
pub mod sync_store;
pub mod usage_index;

pub const CACHE_PARSER_VERSION: i64 = 6;
pub const SYNC_SCHEMA_VERSION: u32 = 2;
