use std::io;
use std::path::PathBuf;

use frappe_studio_core::mcp::{McpServerConfig, run_stdio_server};

fn main() -> anyhow::Result<()> {
    let mut config = McpServerConfig::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scan-root" => {
                if let Some(root) = args.next() {
                    config.default_scan_roots.push(PathBuf::from(root));
                }
            }
            "--bench" => {
                if let Some(bench) = args.next() {
                    config.default_manual_benches.push(PathBuf::from(bench));
                }
            }
            _ => {}
        }
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_server(stdin.lock(), stdout.lock(), &config)
}
