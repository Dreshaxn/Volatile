/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use volatile_engine::workspace::STACK_BYTES;

const USAGE: &str = "Usage:
  volatile-engine serve --stdio          Answer JSON-RPC requests, one per line
  volatile-engine bench <folder> [count] Measure a repository and print JSON
  volatile-engine --version";

fn main() -> ExitCode {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    match arguments
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["serve", "--stdio"] => {
            // The reader parses changed files, so it needs the same stack as the workers.
            let reader = thread::Builder::new()
                .stack_size(STACK_BYTES)
                .spawn(|| volatile_engine::server::serve(io::stdin().lock(), io::stdout()));
            match reader.map(thread::JoinHandle::join) {
                Ok(Ok(())) => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
        ["bench", root, rest @ ..] => {
            let samples = rest
                .first()
                .and_then(|count| count.parse().ok())
                .unwrap_or(200);
            match volatile_engine::bench::run(Path::new(root), samples) {
                Ok(result) => {
                    println!("{result:#}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        ["--version"] => {
            println!("volatile-engine {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
