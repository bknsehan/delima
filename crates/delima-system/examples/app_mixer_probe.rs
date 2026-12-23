//! Prototype probe for the per-application mixer.
//!
//! Reads the live `pactl list sink-inputs` output through the same parser the
//! shell and Settings use, and can apply a level or mute through the same
//! command builders. This is a test artifact: it exists so the prototype can be
//! exercised against a real PipeWire session without launching the desktop.
//!
//! Usage:
//!   app_mixer_probe                 list grouped application rows
//!   app_mixer_probe streams         list every raw stream
//!   app_mixer_probe set-volume APP PERCENT
//!   app_mixer_probe set-mute APP 0|1

use std::process::Command as Process;

use delima_system::Command;

use delima_system::audio::{
    self, AppStream, parse_pactl_streams, set_app_mute_command, set_app_volume_command,
};

fn read_streams() -> Result<Vec<AppStream>, String> {
    let output = Process::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
        .map_err(|error| format!("could not run pactl: {error}"))?;
    if !output.status.success() {
        return Err(format!("pactl exited with {}", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_pactl_streams(&text))
}

fn run(command: Command) -> Result<(), String> {
    let status = Process::new(command.program)
        .args(&command.args)
        .status()
        .map_err(|error| format!("could not run {}: {error}", command.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} exited with {status}", command.display()))
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => match read_streams() {
            Ok(streams) => {
                let rows = audio::group_streams(&streams);
                if rows.is_empty() {
                    println!("no playback streams");
                    return std::process::ExitCode::SUCCESS;
                }
                for row in rows {
                    println!(
                        "app={:?} streams={} percent={} muted={} ids={}",
                        row.app_name,
                        row.streams,
                        row.percent,
                        row.muted,
                        row.stream_ids.join(",")
                    );
                }
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::ExitCode::FAILURE
            }
        },
        Some("streams") => match read_streams() {
            Ok(streams) => {
                for stream in streams {
                    println!(
                        "id={} app={:?} media={:?} percent={} muted={} corked={}",
                        stream.id,
                        stream.app_name,
                        stream.media_name,
                        stream.percent,
                        stream.muted,
                        stream.corked
                    );
                }
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::ExitCode::FAILURE
            }
        },
        Some("set-volume") if args.len() == 3 => {
            let percent: u8 = match args[2].parse() {
                Ok(percent) => percent,
                Err(_) => {
                    eprintln!("percent must be a number");
                    return std::process::ExitCode::FAILURE;
                }
            };
            match read_streams() {
                Ok(streams) => {
                    let rows = audio::group_streams(&streams);
                    let Some(row) = rows.iter().find(|row| row.app_name == args[1]) else {
                        eprintln!("no application named {:?}", args[1]);
                        return std::process::ExitCode::FAILURE;
                    };
                    for id in &row.stream_ids {
                        let Some(command) = set_app_volume_command(id, percent) else {
                            eprintln!("refusing invalid stream id {id:?}");
                            return std::process::ExitCode::FAILURE;
                        };
                        if let Err(error) = run(command) {
                            eprintln!("{error}");
                            return std::process::ExitCode::FAILURE;
                        }
                    }
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        Some("set-mute") if args.len() == 3 => {
            let muted = match args[2].as_str() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => {
                    eprintln!("mute must be 0 or 1");
                    return std::process::ExitCode::FAILURE;
                }
            };
            match read_streams() {
                Ok(streams) => {
                    let rows = audio::group_streams(&streams);
                    let Some(row) = rows.iter().find(|row| row.app_name == args[1]) else {
                        eprintln!("no application named {:?}", args[1]);
                        return std::process::ExitCode::FAILURE;
                    };
                    for id in &row.stream_ids {
                        let Some(command) = set_app_mute_command(id, muted) else {
                            eprintln!("refusing invalid stream id {id:?}");
                            return std::process::ExitCode::FAILURE;
                        };
                        if let Err(error) = run(command) {
                            eprintln!("{error}");
                            return std::process::ExitCode::FAILURE;
                        }
                    }
                    std::process::ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    std::process::ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "usage: app_mixer_probe [streams | set-volume APP PERCENT | set-mute APP 0|1]"
            );
            std::process::ExitCode::from(2)
        }
    }
}