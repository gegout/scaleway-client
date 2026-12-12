//! Installer recipes (BUILD-02..04).
//!
//! Three recipes are built in:
//! * `inference-snap` version `1` ([`inference_snap`]);
//! * `anbox-cloud-appliance` version `1` ([`anbox`]);
//! * `script` version `1` ([`script`]): the operator's own script.
//!
//! Only `script` was run against a live guest. Steps the official documentation
//! does not confirm are gated: they return an error with `gated: true` and
//! run nothing. See `docs/installers.md`.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod anbox;
pub mod common;
pub mod inference_snap;
pub mod script;

use scwc_application::ports::{Installer, InstallerRegistry, RecipeDescriptor};
use std::sync::Arc;

/// The recipes compiled into this crate.
pub struct BuiltinInstallers {
    recipes: Vec<Arc<dyn Installer>>,
}

/// The built-in registry.
pub fn builtin() -> BuiltinInstallers {
    BuiltinInstallers {
        recipes: vec![
            Arc::new(inference_snap::InferenceSnap),
            Arc::new(anbox::AnboxCloudAppliance),
            Arc::new(script::Script),
        ],
    }
}

impl InstallerRegistry for BuiltinInstallers {
    fn get(&self, recipe: &str, version: &str) -> Option<Arc<dyn Installer>> {
        self.recipes
            .iter()
            .find(|r| {
                let d = r.descriptor();
                d.name == recipe && d.version == version
            })
            .cloned()
    }

    fn list(&self) -> Vec<RecipeDescriptor> {
        self.recipes.iter().map(|r| r.descriptor()).collect()
    }
}
