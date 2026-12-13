//! Test support: fakes for every outbound port (QA-03). Nothing here talks
//! to a real cloud, guest or inference endpoint.
#![allow(clippy::unwrap_used, clippy::expect_used)]

pub mod appliance;
pub mod cloud;
pub mod fakes;
pub mod harness;
pub mod upstream;

pub use appliance::{FAKE_CERTIFICATE_PEM, FakeApplianceRecipe};
pub use cloud::{Effect, FakeCloud, Op};
pub use fakes::*;
pub use harness::*;
