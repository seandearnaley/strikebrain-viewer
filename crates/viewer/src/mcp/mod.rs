pub(crate) mod bridge;
pub(crate) mod dialog;
pub(crate) mod http;
pub(crate) mod processor;
pub(crate) mod protocol;
pub(crate) mod stdio;

pub use bridge::McpAccessMode;
pub(crate) use bridge::McpHost;
pub use http::MCP_INSTANCE_VAR;
pub use stdio::{MCP_SUBCOMMAND, run_cli_mcp};
