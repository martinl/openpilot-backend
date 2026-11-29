pub mod app;
#[rustfmt::skip]
#[allow(unsafe_code, clippy::all)]
pub mod cereal;
pub mod common;
pub mod controllers;
pub mod framework;
pub mod initializers;
pub mod middleware;
pub mod models;
pub mod tasks;
pub mod views;
pub mod workers;

pub use framework as loco_rs;
