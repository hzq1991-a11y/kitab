// SPDX-License-Identifier: AGPL-3.0-or-later
// This dependency-free harness can also be run directly with `rustc --test`
// while another agent owns Cargo's shared target directory/lock. Keep the
// PageSize shape identical to lib.rs; the production modules are included as-is.
#![allow(dead_code)]

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageSize {
    pub w: f32,
    pub h: f32,
}

#[path = "../src/layout.rs"]
mod layout;
#[path = "../src/raster.rs"]
mod raster;
