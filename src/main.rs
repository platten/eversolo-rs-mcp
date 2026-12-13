//! Read-only Eversolo MCP server: stdio by default, opt-in loopback HTTP.
//!
//! Usage: `eversolo-rs-mcp <config path> [--http]`. Stdio mode reserves
//! stdout for the protocol, so logs go to stderr only; HTTP mode selects the
//! Streamable HTTP transport in `http` (token and port via environment).

mod config;
mod device;
mod dsp_gateway;
mod http;
mod tools;

use std::path::PathBuf;
use std::process::ExitCode;

use rmcp::serve_server;
use rmcp::transport::stdio_pipes;

const USAGE: &str = "usage: eversolo-rs-mcp <config path> [--http]";

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<(), String> {
    let mut path: Option<String> = None;
    let mut http = false;
    for arg in std::env::args().skip(1) {
        match (arg.as_str(), path.is_none(), http) {
            ("--http", _, false) => http = true,
            (_, true, _) => path = Some(arg),
            _ => return Err(format!("unexpected argument {arg:?}; {USAGE}")),
        }
    }
    let path = path.ok_or_else(|| USAGE.to_string())?;

    let config = config::Config::load(&PathBuf::from(path)).map_err(|e| format!("config: {e}"))?;
    // Private DSP snapshot root; overridable for deployments and tests.
    let data_dir = std::env::var_os("EVERSOLO_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("eversolo-rs-mcp-{}", std::process::id()))
        });
    let devices = config
        .devices
        .iter()
        .map(|device| {
            device::Device::new(
                device.binding(),
                device.host.parse().expect("host validated by config"),
                device.port,
                &data_dir,
            )
        })
        .collect();
    let tools = tools::EversoloTools::new(devices);

    if http {
        let options = http::Options::from_env()?;
        return http::serve(tools, options).await;
    }

    let service = serve_server(tools, stdio_pipes())
        .await
        .map_err(|e| format!("serve: {e}"))?;
    let _ = service.waiting().await;
    Ok(())
}
