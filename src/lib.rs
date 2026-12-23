//! NUMParser-compatible catalogue, search and release generation.

pub mod cli;
pub mod collections;
pub mod config;
pub mod cover;
pub mod diagnostics;
pub mod files;
pub mod http;
pub mod https;
pub mod jobs;
pub mod migrate;
pub mod model;
mod nic;
pub mod parser;
pub mod releases;
pub mod scan;
pub mod search;
pub mod store;
pub mod tmdb;
pub mod web;
