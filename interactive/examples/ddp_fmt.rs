//! Format pipe-form DDIR source files.
//!
//! Usage:
//!   ddp_fmt [--width N] FILE              # formatted source on stdout
//!   ddp_fmt --write [--width N] FILE...   # rewrite files in place
//!   ddp_fmt --check [--width N] FILE...   # exit nonzero if files differ
//!   ddp_fmt [--width N]                   # stdin to stdout

use std::io::{self, Read};

use interactive::format::{format_ddp, DEFAULT_WIDTH};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Print,
    Write,
    Check,
}

fn usage() -> ! {
    eprintln!("usage: ddp_fmt [--write | --check] [--width N] [FILE ...]");
    std::process::exit(2);
}

fn main() {
    let mut mode = Mode::Print;
    let mut width = DEFAULT_WIDTH;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--write" => {
                if mode != Mode::Print {
                    usage();
                }
                mode = Mode::Write;
            }
            "--check" => {
                if mode != Mode::Print {
                    usage();
                }
                mode = Mode::Check;
            }
            "--width" => {
                width = args
                    .next()
                    .unwrap_or_else(|| usage())
                    .parse()
                    .unwrap_or_else(|_| usage());
            }
            "-h" | "--help" => usage(),
            flag if flag.starts_with('-') => usage(),
            file => files.push(file.to_string()),
        }
    }

    if files.is_empty() {
        if mode != Mode::Print {
            usage();
        }
        let mut source = String::new();
        io::stdin().read_to_string(&mut source).expect("read stdin");
        match format_ddp(&source, width) {
            Ok(formatted) => print!("{formatted}"),
            Err(error) => {
                eprintln!("ddp_fmt: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    if mode == Mode::Print && files.len() != 1 {
        usage();
    }

    let mut failed = false;
    for file in files {
        let source = match std::fs::read_to_string(&file) {
            Ok(source) => source,
            Err(error) => {
                eprintln!("ddp_fmt: {file}: {error}");
                failed = true;
                continue;
            }
        };
        let formatted = match format_ddp(&source, width) {
            Ok(formatted) => formatted,
            Err(error) => {
                eprintln!("ddp_fmt: {file}: {error}");
                failed = true;
                continue;
            }
        };
        match mode {
            Mode::Print => print!("{formatted}"),
            Mode::Write if formatted != source => {
                if let Err(error) = std::fs::write(&file, formatted) {
                    eprintln!("ddp_fmt: {file}: {error}");
                    failed = true;
                }
            }
            Mode::Check if formatted != source => {
                eprintln!("would reformat: {file}");
                failed = true;
            }
            Mode::Write | Mode::Check => {}
        }
    }
    if failed {
        std::process::exit(1);
    }
}
