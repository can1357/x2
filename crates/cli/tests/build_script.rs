//! Runs the unit tests of `build.rs`'s helper modules, which Cargo never tests in place.
#![allow(dead_code)]

#[path = "../build/libsystem.rs"]
mod libsystem;
#[path = "../build/startup_order.rs"]
mod startup_order;
