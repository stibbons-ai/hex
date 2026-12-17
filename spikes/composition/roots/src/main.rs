//! `composition-spike <explicit|shaku> <settings> <fallback-log> <document@received-unix-seconds>...`
//!
//! Files text Documents with the production-shaped adapters and prints one line per Document.

use std::path::Path;
use std::process::ExitCode;
use std::{env, fs};

use composition_spike_inner::application::Document;
use composition_spike_inner::domain::ReceivedAt;
use composition_spike_roots::startup::block_on;
use composition_spike_roots::{explicit, shaku_root};

const USAGE: &str = "usage: composition-spike <explicit|shaku> <settings> <fallback-log> <document@received-unix-seconds>...";

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn document(arg: &str) -> Option<Document> {
    let (path, received) = arg.rsplit_once('@')?;
    Some(Document {
        name: Path::new(path).file_name()?.to_str()?.to_owned(),
        bytes: fs::read(path).ok()?,
        received_at: ReceivedAt::from_unix_seconds(received.parse().ok()?).ok()?,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let (Some(root), Some(settings), Some(log)) = (args.first(), args.get(1), args.get(2)) else {
        return usage();
    };
    let Some(documents) = args[3..]
        .iter()
        .map(|arg| document(arg))
        .collect::<Option<Vec<_>>>()
    else {
        return usage();
    };
    let (settings, log) = (Path::new(settings), Path::new(log));
    let workers = match root.as_str() {
        "explicit" => block_on(explicit::production(settings, log, documents)),
        "shaku" => block_on(shaku_root::production(settings, log, documents)),
        _ => {
            return usage();
        }
    };
    match workers {
        Ok(workers) => {
            for worker in workers {
                println!("{}", worker.join().expect("Filing worker panicked"));
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("startup failed: {error}");
            ExitCode::FAILURE
        }
    }
}
