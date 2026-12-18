//! hex service: the composition root. Selects the concrete services, then serves the local
//! control socket until SIGINT or SIGTERM.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use hex_adapters::control::Endpoint;
use hex_adapters::signal::ShutdownSignal;
use hex_adapters::{config, diagnose};
use hex_application::ReportStatus;

const USAGE: &str = "usage: hex-server --config <file>";

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let [flag, config_path] = args.as_slice() else {
        diagnose!("{USAGE}");
        return ExitCode::from(2);
    };
    if flag != "--config" {
        diagnose!("{USAGE}");
        return ExitCode::from(2);
    }
    let config_path = PathBuf::from(config_path);
    let settings = match config::load(&config_path) {
        Ok(settings) => settings,
        Err(e) => {
            diagnose!("hex-server: config {}: {e}", config_path.display());
            return ExitCode::FAILURE;
        }
    };
    let socket = settings.socket.as_path().display();
    // Before binding, so a signal as soon as the socket exists still shuts down cleanly.
    let shutdown = match ShutdownSignal::install() {
        Ok(shutdown) => shutdown,
        Err(e) => {
            diagnose!("hex-server: cannot install signal handlers: {e}");
            return ExitCode::FAILURE;
        }
    };
    let endpoint = match Endpoint::bind(&settings.socket) {
        Ok(endpoint) => endpoint,
        Err(e) => {
            diagnose!("hex-server: control socket {socket}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let status = ReportStatus::start();
    diagnose!("hex-server: serving status on {socket}");
    let served = endpoint.serve(&status, &shutdown);
    drop(endpoint);
    match served {
        Ok(()) => {
            diagnose!("hex-server: stopped");
            ExitCode::SUCCESS
        }
        Err(e) => {
            diagnose!("hex-server: control socket {socket} failed: {e}");
            ExitCode::FAILURE
        }
    }
}
