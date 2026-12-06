//! The title's names for shaders, by the hash the runtime names them by.

use std::collections::HashMap;

use crate::shaders::Row;

/// The shader index by the 16 hex digits a run's log and a capture name a
/// shader by. A container found in several carriers keeps its first row.
#[derive(Default)]
pub struct Names(HashMap<String, Row>);

impl Names {
    pub fn new(rows: &[Row]) -> Names {
        let mut map = HashMap::new();
        for row in rows {
            map.entry(row.hash16.clone()).or_insert_with(|| row.clone());
        }
        Names(map)
    }

    pub fn get(&self, hash16: &str) -> Option<&Row> {
        self.0.get(hash16)
    }

    /// The title's name of the shader, else its hash.
    pub fn label(&self, hash16: &str) -> String {
        self.get(hash16).map_or_else(|| hash16.to_owned(), |r| r.name.clone())
    }

    /// The family of the shader's name, else `pso`: what a file of a draw
    /// with it is called.
    pub fn family(&self, hash16: &str) -> String {
        self.get(hash16).map_or_else(|| "pso".to_owned(), |r| r.family.clone())
    }
}
