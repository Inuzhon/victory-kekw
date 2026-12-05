//! The receipt: one JSON object per line about what the Lua host did, for
//! bug reports and unattended runs (`PALMHOOK_LUA_LOG=<file.jsonl>`).

use std::{io::Write, time::Instant};

use serde_json::{Map, Value, json};

pub(crate) struct Receipt {
    out: Option<Box<dyn Write>>,
    started: Instant,
}

impl Receipt {
    pub(crate) fn new(out: Option<Box<dyn Write>>) -> Self {
        Self {
            out,
            started: Instant::now(),
        }
    }

    /// Append `{"event": event, "ms": since start, ...fields}` and flush, so
    /// the file is complete up to the last line even after a crash.
    pub(crate) fn event(&mut self, event: &str, fields: Value) {
        let Some(out) = self.out.as_mut() else { return };
        let mut line = Map::new();
        line.insert("event".into(), json!(event));
        line.insert(
            "ms".into(),
            json!(self.started.elapsed().as_millis() as u64),
        );
        if let Value::Object(fields) = fields {
            line.extend(fields);
        }
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        if out
            .write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            // A full disk or a removed folder must not disturb the game.
            self.out = None;
        }
    }
}
