use std::io::{self, Read};

use anyhow::Result;

#[derive(Default)]
pub struct StdinDemoBackend;

impl StdinDemoBackend {
    pub fn backend_name(&self) -> &'static str {
        "stdin-demo"
    }

    pub fn read_text(&mut self) -> Result<String> {
        let mut buffer = String::new();
        io::stdin().read_to_string(&mut buffer)?;
        Ok(buffer)
    }
}
