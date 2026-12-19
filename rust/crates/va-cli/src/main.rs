//! Headless CLI for text/WAV/voice execution, plugin validation, discovery scan, and benchmarks.

mod bench_cmd;
mod plugins_cmd;
mod runner;
mod yaml_lite;

use std::path::PathBuf;
use std::process::ExitCode;

use runner::{ReplOptions, ScanOptions, TextOptions, VoiceOptions, WavOptions};

fn print_usage() {
    println!(
        "va-cli — Offline Windows Voice Assistant CLI

USAGE:
  va-cli text \"<utterance>\" [--config <path>] [--dry-run] [--no-tts] [--json]
  va-cli repl [--config <path>] [--dry-run] [--no-tts]
  va-cli voice [--config <path>] [--no-tts]
  va-cli --voice [--config <path>] [--no-tts]
  va-cli wav <path.wav> [--config <path>] [--dry-run] [--no-tts] [--json]
  va-cli plugins <validate|test|conflicts> [--dir <plugins_dir>]
  va-cli scan [--config <path>] [--refresh]
  va-cli bench [--config <path>]
  va-cli --help"
    );
}

fn take_opt_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    if *idx + 1 >= args.len() {
        return Err(format!("missing value for {flag}"));
    }
    *idx += 1;
    Ok(args[*idx].clone())
}

fn dispatch(args: &[String]) -> i32 {
    if args.is_empty() {
        print_usage();
        return 0;
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "text" => parse_and_run_text(&args[1..]),
        "repl" => parse_and_run_repl(&args[1..]),
        "voice" | "--voice" => parse_and_run_voice(&args[1..]),
        "wav" => parse_and_run_wav(&args[1..]),
        "plugins" => parse_and_run_plugins(&args[1..]),
        "scan" => parse_and_run_scan(&args[1..]),
        "bench" => parse_and_run_bench(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand '{other}'");
            print_usage();
            1
        }
    }
}

fn parse_and_run_text(args: &[String]) -> i32 {
    let mut utterance: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut no_tts = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "--dry-run" => dry_run = true,
            "--no-tts" => no_tts = true,
            "--json" => json = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            arg if arg.starts_with("--") => {
                eprintln!("error: unknown flag '{arg}' for text");
                return 1;
            }
            arg => {
                if utterance.is_none() {
                    utterance = Some(arg.to_string());
                } else {
                    eprintln!("error: unexpected positional argument '{arg}'");
                    return 1;
                }
            }
        }
        i += 1;
    }

    let Some(utterance) = utterance else {
        eprintln!("error: missing <utterance> for 'va-cli text'");
        return 1;
    };

    runner::cmd_text(TextOptions {
        utterance,
        config,
        dry_run,
        no_tts,
        json,
    })
}

fn parse_and_run_repl(args: &[String]) -> i32 {
    let mut config: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut no_tts = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "--dry-run" => dry_run = true,
            "--no-tts" => no_tts = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown argument '{other}' for repl");
                return 1;
            }
        }
        i += 1;
    }

    runner::cmd_repl(ReplOptions {
        config,
        dry_run,
        no_tts,
    })
}

fn parse_and_run_voice(args: &[String]) -> i32 {
    let mut config: Option<PathBuf> = None;
    let mut no_tts = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "--no-tts" => no_tts = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown argument '{other}' for voice");
                return 1;
            }
        }
        i += 1;
    }

    runner::cmd_voice(VoiceOptions { config, no_tts })
}

fn parse_and_run_wav(args: &[String]) -> i32 {
    let mut wav_path: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut no_tts = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "--dry-run" => dry_run = true,
            "--no-tts" => no_tts = true,
            "--json" => json = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            arg if arg.starts_with("--") => {
                eprintln!("error: unknown flag '{arg}' for wav");
                return 1;
            }
            arg => {
                if wav_path.is_none() {
                    wav_path = Some(PathBuf::from(arg));
                } else {
                    eprintln!("error: unexpected positional argument '{arg}'");
                    return 1;
                }
            }
        }
        i += 1;
    }

    let Some(wav_path) = wav_path else {
        eprintln!("error: missing <path.wav> for 'va-cli wav'");
        return 1;
    };

    runner::cmd_wav(WavOptions {
        wav_path,
        config,
        dry_run,
        no_tts,
        json,
    })
}

fn parse_and_run_plugins(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("error: expected subcommand: validate | test | conflicts");
        return 1;
    }
    let action = args[0].as_str();
    if matches!(action, "-h" | "--help") {
        print_usage();
        return 0;
    }

    let mut dir: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--dir" | "--plugins-dir") => match take_opt_value(args, &mut i, flag) {
                Ok(v) => dir = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            arg if arg.starts_with("--") => {
                eprintln!("error: unknown flag '{arg}' for plugins");
                return 1;
            }
            arg => {
                if dir.is_none() {
                    dir = Some(PathBuf::from(arg));
                } else {
                    eprintln!("error: unexpected positional argument '{arg}'");
                    return 1;
                }
            }
        }
        i += 1;
    }

    match action {
        "validate" => plugins_cmd::cmd_validate(dir.as_deref()),
        "test" => plugins_cmd::cmd_test(dir.as_deref()),
        "conflicts" => plugins_cmd::cmd_conflicts(dir.as_deref()),
        other => {
            eprintln!("error: unknown plugins action '{other}' (expected validate|test|conflicts)");
            1
        }
    }
}

fn parse_and_run_scan(args: &[String]) -> i32 {
    let mut config: Option<PathBuf> = None;
    let mut refresh = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "--refresh" => refresh = true,
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown argument '{other}' for scan");
                return 1;
            }
        }
        i += 1;
    }

    runner::cmd_scan(ScanOptions { config, refresh })
}

fn parse_and_run_bench(args: &[String]) -> i32 {
    let mut config: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => match take_opt_value(args, &mut i, "--config") {
                Ok(v) => config = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            other => {
                eprintln!("error: unknown argument '{other}' for bench");
                return 1;
            }
        }
        i += 1;
    }

    bench_cmd::cmd_bench(config)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = dispatch(&args);
    if code == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
