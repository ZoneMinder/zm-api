//! Configuration of the MCP server at `/mcp`, which lets an assistant such as
//! Claude or Home Assistant ask about the cameras. See
//! `src/service/assistant/`.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Serve `/mcp`. Off, the path answers 404.
    pub enabled: bool,
    /// Let tools return pictures from events and live cameras. An assistant
    /// that runs in the cloud, such as Claude, then receives the picture.
    pub send_pictures: bool,
    /// How long one tool call may take. Asking a monitor's vision model to
    /// describe a live picture may take
    /// `zmnext.commands.describe_timeout_secs` on top.
    pub call_timeout_seconds: u64,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            send_pictures: false,
            call_timeout_seconds: 10,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_off_and_sends_no_pictures_by_default() {
        let c = McpConfig::default();
        assert!(!c.enabled);
        assert!(!c.send_pictures);
    }
}
