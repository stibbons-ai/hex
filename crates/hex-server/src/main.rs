//! hex service binary: `hex-server --config <file>`.

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use hex_adapters::diagnose;

const USAGE: &str = "usage: hex-server --config <file>";

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag, config_path] if flag == "--config" => {
            hex_server::run(Path::new(config_path), None, &[])
        }
        _ => {
            diagnose!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
